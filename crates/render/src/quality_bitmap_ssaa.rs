//! High quality pictures and supersampled exports. A picture drawn
//! smoothly (not in draft, not one-bit black and white) is resampled
//! from its pixels to the screen with a proper filter instead of the
//! bilinear pattern: Mitchell-Netravali when it is enlarged, Lanczos-3
//! of a bandwidth that follows the exact scale when it is shrunk, so
//! the step from one reduced level to the next does not show as a pop
//! (#5924). Two pictures of one solid colour that meet on a whole
//! pixel meet without a pale seam (#853). An export may draw at two
//! or four times its pixels and average back down (#5925), a strip at
//! a time, so the whole supersampled page is never in memory.

// The picture drawing in lib.rs calls these. A helper not yet called
// from there, or one only the tests reach, still keeps the build
// warning-free.
#![allow(dead_code)]

use tiny_skia::{Pixmap, PremultipliedColorU8};
use tracedraw_core::geometry::Affine;

use crate::RenderOptions;

/// How a picture is drawn, a continuous level of detail from its
/// pixels-to-screen map: the whole mip level to draw from, and when
/// the exact size falls between two levels, the next coarser level
/// and how much of it to mix in (0 to 1). The mix is `None` at level
/// 0's neighbourhood and where the fraction is too small to see, so a
/// picture at its own size or a hair coarser never pays for a second
/// decode.
///
/// `max_level` is the deepest reduced level kept ([`crate::image_cache`
/// keeps 12]). The scale is the larger of the two axis lengths of `m`
/// (picture pixels to screen pixels): the level follows the coarser
/// axis, the finer axis has samples to spare.
pub(super) fn bitmap_lod(m: Affine, max_level: u32) -> (u32, Option<(u32, f32)>) {
    let c = m.as_coeffs();
    let scale = c[0].hypot(c[1]).max(c[2].hypot(c[3]));
    if !scale.is_finite() || scale <= 0.0 || scale >= 0.5 {
        return (0, None);
    }
    let lod = (0.5 / scale).log2().clamp(0.0, f64::from(max_level));
    let base = lod.floor() as u32;
    let frac = (lod - f64::from(base)) as f32;
    if base < max_level && frac > 0.02 {
        (base, Some((base + 1, frac)))
    } else {
        (base, None)
    }
}

/// The reduced level to decode for a separable resample of an upright
/// picture drawn at `scale` screen pixels per source pixel: the level
/// whose own scale (`scale * 2^level`) stays at or above 0.375, so at
/// least about two and a half samples of the level land in each output
/// pixel and a Lanczos-3 kernel there has a dozen or two taps, not
/// hundreds. Level 0 at and above three quarters of a source pixel.
pub(super) fn mip_for_minify(scale: f64, max_level: u32) -> u32 {
    if !scale.is_finite() || scale <= 0.0 {
        return 0;
    }
    if scale >= 0.75 {
        return 0;
    }
    let level = (0.75 / scale).log2().floor();
    if level <= 0.0 {
        return 0;
    }
    if level >= f64::from(u32::MAX) {
        return max_level;
    }
    (level as u32).min(max_level)
}

/// Mix two pictures of the same size, `weight` of `coarse` (0 keeps
/// `fine`, 1 keeps `coarse`), each premultiplied channel linearly.
/// Pictures of different sizes, a weight that is not a number, or a
/// weight outside 0 to 1 give `None`. Two pictures of one colour mix
/// to that colour exactly: the weights add to one, so any constant
/// `[r, g, b, a]` comes back bit for bit.
pub(super) fn blend_mip_pixmaps(fine: &Pixmap, coarse: &Pixmap, weight: f32) -> Option<Pixmap> {
    if fine.width() != coarse.width() || fine.height() != coarse.height() {
        return None;
    }
    if !weight.is_finite() {
        return None;
    }
    let w = weight.clamp(0.0, 1.0);
    if w <= 0.0 {
        return Some(fine.clone());
    }
    if w >= 1.0 {
        return Some(coarse.clone());
    }
    let mut out = Pixmap::new(fine.width(), fine.height())?;
    let fine = fine.data();
    let coarse = coarse.data();
    for (o, (f, c)) in out
        .data_mut()
        .chunks_exact_mut(4)
        .zip(fine.chunks_exact(4).zip(coarse.chunks_exact(4)))
    {
        for k in 0..4 {
            let mixed = f32::from(f[k]) * (1.0 - w) + f32::from(c[k]) * w;
            o[k] = (mixed + 0.5) as u8;
        }
    }
    Some(out)
}

/// The Mitchell-Netravali filter, B = C = 1/3: the standard high-end
/// print and display cubic. Support of two source pixels, crisp
/// without the ringing halos of a sharper cubic, so an enlarged
/// picture keeps its edges without a bright or dark line along them.
pub(super) fn mitchell_netravali(x: f64) -> f64 {
    let x = x.abs();
    if !x.is_finite() {
        return 0.0;
    }
    // B = C = 1/3.
    const B: f64 = 1.0 / 3.0;
    const C: f64 = 1.0 / 3.0;
    if x >= 2.0 {
        return 0.0;
    }
    let x2 = x * x;
    let x3 = x2 * x;
    if x < 1.0 {
        ((12.0 - 9.0 * B - 6.0 * C) * x3
            + (-18.0 + 12.0 * B + 6.0 * C) * x2
            + (6.0 - 2.0 * B))
            / 6.0
    } else {
        ((-B - 6.0 * C) * x3
            + (6.0 * B + 30.0 * C) * x2
            + (-12.0 * B - 48.0 * C) * x
            + (8.0 * B + 24.0 * C))
            / 6.0
    }
}

/// Lanczos-3, `a = 3`: sinc times a windowed sinc. Evaluated at
/// `t` in source pixels already divided by the kernel's radius, so
/// the window ends at 3 either way. `t` of exactly 0 is 1.
pub(super) fn lanczos3(t: f64) -> f64 {
    if !t.is_finite() {
        return 0.0;
    }
    let t = t.abs();
    if t >= 3.0 {
        return 0.0;
    }
    if t < 1e-8 {
        return 1.0;
    }
    let px = std::f64::consts::PI * t;
    let p3 = px / 3.0;
    px.sin() * p3.sin() / (px * p3)
}

/// One destination column or row: where it lands in the source, which
/// source pixels it reads, and how much of each. Weights of one axis
/// are worked out once for the whole picture, not once per pixel.
struct Taps {
    /// Source coordinate of the destination pixel's centre.
    centre: f64,
    /// First source pixel index (already clamped to the picture).
    start: usize,
    /// Weight of each of `start..start + weights.len()`.
    weights: Vec<f64>,
}

/// Taps of one axis of an upright map: `dest = scale * src + offset`,
/// destination pixels `0..dest_n`, source of `src_n` pixels. `kernel`
/// is Mitchell at enlargement (fixed support of two source pixels) or
/// Lanczos-3 of a bandwidth that follows `scale` at shrink and on a
/// mixed axis (`3 / scale.min(1.0)` source pixels). Edge source
/// pixels are clamped into the picture, so a filter that reaches past
/// the edge reads the edge pixel again rather than a made-up black.
fn axis_taps(
    dest_n: u32,
    src_n: u32,
    scale: f64,
    offset: f64,
    lanczos: bool,
) -> Option<Vec<Taps>> {
    if dest_n == 0 || src_n == 0 {
        return None;
    }
    if !scale.is_finite() || !offset.is_finite() || scale == 0.0 {
        return None;
    }
    let src_n = src_n as f64;
    let bandwidth = scale.abs().min(1.0);
    let radius = if lanczos {
        3.0 / bandwidth
    } else {
        2.0
    };
    if !radius.is_finite() || radius <= 0.0 {
        return None;
    }
    let last = (src_n - 1.0) as usize;
    let mut taps = Vec::with_capacity(dest_n as usize);
    for d in 0..dest_n {
        // Destination pixel centre back through the map. A mirrored
        // axis (negative scale) maps the same way.
        let centre = ((d as f64 + 0.5) - offset) / scale - 0.5;
        if !centre.is_finite() {
            return None;
        }
        // A destination pixel entirely off this side of the picture
        // reads the nearest edge pixel alone, not the whole picture
        // (a huge coordinate would otherwise clamp to every pixel).
        if centre + radius < 0.0 {
            taps.push(Taps {
                centre,
                start: 0,
                weights: vec![1.0],
            });
            continue;
        }
        if centre - radius > src_n - 1.0 {
            taps.push(Taps {
                centre,
                start: last,
                weights: vec![1.0],
            });
            continue;
        }
        let lo = ((centre - radius).floor().max(0.0) as usize).min(last);
        let hi = ((centre + radius).ceil().max(0.0) as usize).min(last);
        // `hi` cannot pass `src_n - 1`, and `lo` cannot pass `hi`.
        let count = hi.saturating_sub(lo) + 1;
        let mut weights = Vec::with_capacity(count);
        let mut total = 0.0;
        for i in lo..=hi {
            let delta = i as f64 - centre;
            let w = if lanczos {
                // Shrink: the kernel is stretched in source pixels, so
                // evaluate Lanczos at `delta * scale.min(1.0)`, whose
                // support is `radius`. Enlarge on a mixed axis: the
                // same formula keeps a support of three source pixels.
                lanczos3(delta * bandwidth)
            } else {
                mitchell_netravali(delta)
            };
            if !w.is_finite() {
                return None;
            }
            weights.push(w);
            total += w;
        }
        // Normalise so the weights of every destination pixel add to
        // one: a picture of one colour comes back that colour bit for
        // bit, and two such pictures that share an edge share it with
        // no pale seam (#853). With no usable taps at the edge, take
        // the nearest pixel instead of leaving a transparent sample.
        if total > 1e-12 {
            for w in &mut weights {
                *w /= total;
            }
        } else {
            taps.push(Taps {
                centre,
                start: (centre.round() as usize).min(last),
                weights: vec![1.0],
            });
            continue;
        }
        taps.push(Taps {
            centre,
            start: lo,
            weights,
        });
    }
    Some(taps)
}

/// Write a premultiplied RGBA pixel. Each channel is held in `0..=a`
/// so the picture stays a valid premultiplied RGBA one.
#[inline]
fn set_pix(data: &mut [u8], a: u8, r: u8, g: u8, b: u8) {
    if let Some(px) = data.get_mut(0..4) {
        px[0] = r.min(a);
        px[1] = g.min(a);
        px[2] = b.min(a);
        px[3] = a;
    }
}

/// Round a filtered premultiplied pixel to bytes: alpha as it lands,
/// colour at or under it. Weights that add to one make a constant
/// colour come back bit for bit: the sum is that colour, and the
/// extra half a unit rounds a value a hair under a whole number back
/// onto it.
#[inline]
pub(super) fn round_pm(acc: [f64; 4]) -> [u8; 4] {
    let a = (acc[3] + 0.5).clamp(0.0, 255.0) as u8;
    [
        ((acc[0] + 0.5).clamp(0.0, f64::from(a)) as u8).min(a),
        ((acc[1] + 0.5).clamp(0.0, f64::from(a)) as u8).min(a),
        ((acc[2] + 0.5).clamp(0.0, f64::from(a)) as u8).min(a),
        a,
    ]
}

/// One source row through the taps of a strip of destination
/// columns, into `out` (4 bytes a pixel). `false` when an index or a
/// write misses, which should not happen for taps built by
/// [`axis_taps`] and an `out` as long as the taps.
fn filter_row(row: &[u8], taps: &[Taps], out: &mut [u8]) -> bool {
    if out.len() < taps.len() * 4 {
        return false;
    }
    for (dx, col) in taps.iter().enumerate() {
        let mut acc = [0.0f64; 4];
        for (n, &w) in col.weights.iter().enumerate() {
            if w == 0.0 {
                continue;
            }
            let Some(at) = (col.start + n).checked_mul(4) else {
                return false;
            };
            let Some(px) = row.get(at..at + 4) else {
                return false;
            };
            acc[0] += w * f64::from(px[0]);
            acc[1] += w * f64::from(px[1]);
            acc[2] += w * f64::from(px[2]);
            acc[3] += w * f64::from(px[3]);
        }
        let [r, g, b, a] = round_pm(acc);
        let at = dx * 4;
        let Some(dst) = out.get_mut(at..at + 4) else {
            return false;
        };
        dst[0] = r;
        dst[1] = g;
        dst[2] = b;
        dst[3] = a;
    }
    true
}

/// Source-over of a premultiplied sample onto a premultiplied pixel.
/// A fully opaque sample replaces the pixel exactly, so a solid
/// picture fills its area with its own colour and nothing of what was
/// there (the seam of #853 was a half-covered edge mixing with the
/// page). A fully clear sample leaves the pixel alone.
#[inline]
fn over(dst: &mut [u8], src: [u8; 4]) {
    let a = src[3];
    if a == 0 {
        return;
    }
    if a == 255 || dst.len() < 4 {
        set_pix(dst, a, src[0], src[1], src[2]);
        return;
    }
    let inv = 255 - i32::from(a);
    let mix = |s: u8, d: u8| -> u8 {
        let v = i32::from(s) + (i32::from(d) * inv + 127) / 255;
        v.clamp(0, 255) as u8
    };
    let na = mix(a, dst[3]);
    set_pix(dst, na, mix(src[0], dst[0]), mix(src[1], dst[1]), mix(src[2], dst[2]));
}

/// Multiply of a premultiplied sample onto a premultiplied pixel
/// (overprint simulation). Where the sample is opaque the result is
/// the multiply of the two colours; where it is clear the pixel stays.
#[inline]
fn multiply(dst: &mut [u8], src: [u8; 4]) {
    let a = src[3];
    if a == 0 || dst.len() < 4 {
        return;
    }
    // Straight (un-premultiplied) colours, then multiply, then back.
    let sa = f64::from(a) / 255.0;
    let da = f64::from(dst[3]) / 255.0;
    let straight = |v: u8, aa: f64| -> f64 {
        if aa <= 0.0 {
            0.0
        } else {
            (f64::from(v) / 255.0) / aa
        }
    };
    let mut out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 {
        set_pix(dst, 0, 0, 0, 0);
        return;
    }
    let mixed = |s: u8, d: u8| -> u8 {
        let sc = straight(s, sa);
        let dc = straight(d, da);
        // Multiply the colours, keep the combined coverage.
        let v = sc * dc * out_a * 255.0;
        v.round().clamp(0.0, 255.0) as u8
    };
    let r = mixed(src[0], dst[0]);
    let g = mixed(src[1], dst[1]);
    let b = mixed(src[2], dst[2]);
    out_a = out_a.clamp(0.0, 1.0);
    let na = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    set_pix(dst, na, r, g, b);
}

/// Lay a premultiplied sample onto a premultiplied pixel with
/// `blend`. Only the two modes a picture is drawn with are built
/// here (ordinary source-over, and multiply for overprint
/// simulation); another mode returns `false` and the caller draws the
/// picture the ordinary way.
#[inline]
fn composite(dst: &mut [u8], src: [u8; 4], blend: tiny_skia::BlendMode) -> bool {
    match blend {
        tiny_skia::BlendMode::SourceOver => {
            over(dst, src);
            true
        }
        tiny_skia::BlendMode::Multiply => {
            multiply(dst, src);
            true
        }
        _ => false,
    }
}

/// Draw an upright picture (`m` from its pixels to the target, no
/// turn or slant, as [`crate::snap_upright`] left it) into `target`
/// with a proper filter, over `dst_rect`.destination pixels. Returns
/// `true` when the picture was drawn (or `dst_rect` clipped to
/// nothing), `false` when the caller should draw it the ordinary way
/// (a map that is not a number, a blend mode not built here, a
/// picture or target too large to index).
///
/// Enlarged on both axes: Mitchell-Netravali bicubic, support of two
/// source pixels. Shrunk on either axis (or shrunk on one and
/// enlarged on the other): Lanczos-3, each axis a bandwidth that
/// follows that axis's own scale, so the filter is wide enough to
/// cover every source pixel and narrow enough not to blur past the
/// detail the output can hold. The picture should already be the mip
/// level whose own scale stays at or above about 0.375
/// ([`mip_for_minify`]), so a heavy shrink reads a few dozen taps a
/// pixel, not a few hundred.
///
/// Every destination pixel's weights add to one, so a picture of one
/// colour fills its snapped rectangle with that colour exactly. Two
/// such pictures that meet on a whole pixel meet with no pale seam
/// (#853).
pub(super) fn resample_upright_fine(
    target: &mut Pixmap,
    img: &Pixmap,
    m: [f64; 6],
    dst_rect: tiny_skia::Rect,
    blend_mode: tiny_skia::BlendMode,
) -> bool {
    resample_upright_window(target, img, m, dst_rect, blend_mode,
        [img.width(), img.height()], [0, 0], None)
}

// Compute the filter on the original grid. Only the final addresses are
// translated, so splitting a scanline does not move a kernel or its edge.
pub(super) fn resample_upright_window(
    target: &mut Pixmap,
    img: &Pixmap,
    m: [f64; 6],
    dst_rect: tiny_skia::Rect,
    blend_mode: tiny_skia::BlendMode,
    source: [u32; 2],
    origin: [usize; 2],
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> bool {
    // An upright map only: the other two coefficients are the turn
    // and the slant, and a hair of either is drawn transformed.
    if m[1].abs() > 1e-12 || m[2].abs() > 1e-12 {
        return false;
    }
    let (iw, ih) = (img.width(), img.height());
    let (tw, th) = (target.width(), target.height());
    if iw == 0 || ih == 0 || tw == 0 || th == 0 {
        return true;
    }
    let (iw, ih, tw, th) = (iw as i64, ih as i64, tw as i64, th as i64);
    let sides = [
        dst_rect.left(),
        dst_rect.top(),
        dst_rect.right(),
        dst_rect.bottom(),
    ];
    if !sides.iter().all(|v| v.is_finite()) {
        return false;
    }
    // Clip to the target. `dst_rect` already sits on whole pixels
    // (snap_upright rounded it); a hair of fraction is cut outward so
    // a pixel the rectangle only just covers is still drawn.
    let l = (dst_rect.left().floor() as i64).max(0);
    let t = (dst_rect.top().floor() as i64).max(0);
    let r = (dst_rect.right().ceil() as i64).min(tw);
    let b = (dst_rect.bottom().ceil() as i64).min(th);
    if l >= r || t >= b {
        return true;
    }
    let (dw, dh) = ((r - l) as u32, (b - t) as u32);
    // Taps of each axis, worked out once. Enlargement on both axes
    // takes Mitchell; anything else takes Lanczos-3 of the exact
    // scale, so a mixed axis (one way enlarged, the other shrunk) is
    // filtered as a shrink on the shrunk axis and as a mild enlarge
    // on the other, with no discrete mip step showing through.
    let scale_x = m[0];
    let scale_y = m[3];
    let lanczos = scale_x.abs() < 1.0 || scale_y.abs() < 1.0;
    let Some(mut cols) = axis_taps(dw, source[0], scale_x, m[4] - l as f64, lanczos) else {
        return false;
    };
    let Some(mut rows) = axis_taps(dh, source[1], scale_y, m[5] - t as f64, lanczos) else {
        return false;
    };
    if origin != [0, 0] || source != [img.width(), img.height()] {
        for (axis, start, count) in [(&mut cols, origin[0], iw), (&mut rows, origin[1], ih)] {
            for taps in axis {
                let Some(local) = taps.start.checked_sub(start) else { return false };
                if local.saturating_add(taps.weights.len()) > count as usize { return false; }
                taps.start = local;
            }
        }
    }
    let src = img.data();
    let src_w = iw as usize;
    let dst_w = tw as usize;
    let ih_us = ih as usize;
    let min_sy = rows.iter().map(|row| row.start).min().unwrap_or(0);
    let max_sy = rows
        .iter()
        .map(|row| row.start.saturating_add(row.weights.len()))
        .max()
        .unwrap_or(0)
        .min(ih_us);
    let mid_h = max_sy.saturating_sub(min_sy);
    if mid_h == 0 {
        return true;
    }
    let (Some(start_byte), Some(end_byte)) = (
        min_sy.checked_mul(src_w).and_then(|n| n.checked_mul(4)),
        max_sy.checked_mul(src_w).and_then(|n| n.checked_mul(4)),
    ) else {
        return false;
    };
    let Some(src_slice) = src.get(start_byte..end_byte) else {
        return false;
    };
    // Two passes through a strip of columns at a time: the whole
    // intermediate picture of a page-sized enlarge would be larger
    // than the page itself, and a strip of 64 columns stays a few
    // megabytes whatever the picture. The first pass resamples only
    // the source rows needed by `rows` (`min_sy..max_sy`), the second
    // walks those columns down the destination rows and lays them on
    // the target.
    const STRIP: usize = 64;
    // Every row is fully overwritten, including the narrower final strip.
    let Some(mid_len) = STRIP.min(dw as usize).checked_mul(mid_h).and_then(|n| n.checked_mul(4)) else {
        return false;
    };
    if crate::is_cancelled(cancel) { return false; }
    let _mid_held = crate::render_memory::track_scratch(mid_len);
    let mut mid = Vec::new();
    if mid.try_reserve_exact(mid_len).is_err() {
        return false;
    }
    mid.resize(mid_len, 0);
    let mut ok = true;
    for x0 in (0..dw as usize).step_by(STRIP) {
        if !ok || crate::is_cancelled(cancel) {
            return false;
        }
        let strip = STRIP.min(dw as usize - x0);
        let Some(this_strip) = cols.get(x0..x0 + strip) else {
            return false;
        };
        let mid_w = strip;
        for (sy, row) in src_slice.chunks_exact(src_w * 4).enumerate() {
            let Some(out_at) = sy.checked_mul(mid_w).and_then(|at| at.checked_mul(4)) else {
                ok = false;
                break;
            };
            let Some(out) = mid.get_mut(out_at..out_at + mid_w * 4) else {
                ok = false;
                break;
            };
            if !filter_row(row, this_strip, out) {
                ok = false;
                break;
            }
        }
        if !ok {
            break;
        }
        // Second pass: each destination row of this strip from the
        // middle picture's rows, then onto the target.
        let data = target.data_mut();
        for (dy, row_taps) in rows.iter().enumerate() {
            let ty = t as usize + dy;
            if ty >= th as usize {
                ok = false;
                break;
            }
            let Some(row_at) = ty.checked_mul(dst_w).and_then(|at| at.checked_mul(4)) else {
                ok = false;
                break;
            };
            for dx in 0..this_strip.len() {
                let tx = l as usize + x0 + dx;
                if tx >= dst_w {
                    ok = false;
                    break;
                }
                let mut acc = [0.0f64; 4];
                for (n, &w) in row_taps.weights.iter().enumerate() {
                    if w == 0.0 {
                        continue;
                    }
                    let Some(sy) = (row_taps.start + n).checked_sub(min_sy) else {
                        ok = false;
                        break;
                    };
                    let at = (sy * mid_w + dx) * 4;
                    let Some(px) = mid.get(at..at + 4) else {
                        ok = false;
                        break;
                    };
                    acc[0] += w * f64::from(px[0]);
                    acc[1] += w * f64::from(px[1]);
                    acc[2] += w * f64::from(px[2]);
                    acc[3] += w * f64::from(px[3]);
                }
                if !ok {
                    break;
                }
                let sample = round_pm(acc);
                let at = row_at + tx * 4;
                let Some(dst) = data.get_mut(at..at + 4) else {
                    ok = false;
                    break;
                };
                if !composite(dst, sample, blend_mode) {
                    ok = false;
                    break;
                }
            }
            if !ok {
                break;
            }
        }
    }
    ok
}

/// Draw a turned or slanted picture (`m` from its pixels to the
/// target) with a Mitchell-Netravali 4 by 4 kernel, over the part of
/// the target the picture's box covers. When `coarse` and `frac` are
/// given (a shrink of a turned picture, the next coarser level `frac`
/// of the way) each destination pixel is the mix of the two levels,
/// so the step from one reduced level to the next does not pop
/// (#5924). Returns `true` when drawn or when the picture's box
/// misses the target, `false` when the caller should draw it the
/// ordinary way.
///
/// The inverse map takes each destination pixel centre in the box
/// back to the picture. Source pixels past the edge contribute
/// nothing (their weight is dropped and the rest renormalised), so a
/// turned picture has a clean edge rather than a smeared one. A
/// picture of one colour still fills its inside with that colour:
/// there the weights of the inside pixels all add to one.
pub(super) fn resample_transformed_bicubic(
    target: &mut Pixmap,
    img: &Pixmap,
    coarse: Option<&Pixmap>,
    frac: f32,
    m: [f64; 6],
    blend_mode: tiny_skia::BlendMode,
    anti_alias: bool,
) -> bool {
    transformed(target, Pixels::Full(img), coarse.map(Pixels::Full), frac, m, blend_mode, anti_alias)
}

// Both readers expose the same logical coordinates to the Mitchell kernel.
// Only the storage address changes at a tile boundary.
pub(super) enum Pixels<'a> {
    Full(&'a Pixmap),
    #[cfg(not(target_arch = "wasm32"))]
    Tile {
        store: std::sync::Arc<crate::bitmap_tiles::Store>,
        size: [u32; 2],
        cancel: Option<&'a std::sync::atomic::AtomicBool>,
        block: Option<([usize; 2], Pixmap)>,
        side: usize,
    },
}

impl Pixels<'_> {
    fn size(&self) -> (i64,i64) {
        match self {
            Self::Full(img) => (img.width().into(), img.height().into()),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Tile { size, .. } => (size[0].into(),size[1].into()),
        }
    }

    fn window(&mut self, x: f64, y: f64) -> Option<(&Pixmap,[usize; 2])> {
        match self {
            Self::Full(img) => Some((*img,[0,0])),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Tile {store,size,cancel,block,side} => {
                if crate::is_cancelled(*cancel) {return None;}
                let w = size[0] as usize;
                let h = size[1] as usize;
                let a = (x as usize).min(w.checked_sub(1)?) / *side * *side;
                let b = (y as usize).min(h.checked_sub(1)?) / *side * *side;
                let origin = [a.saturating_sub(3), b.saturating_sub(3)];
                if block.as_ref().is_none_or(|(p,_)| *p != origin) {
                    let bounds = [origin[0], origin[1], (a+*side+3).min(w), (b+*side+3).min(h)];
                    *block = Some((origin,store.window_from(bounds,origin,*cancel)?));
                }
                let (position, image) = block.as_ref()?;
                Some((image,*position))
            }
        }
    }
}

pub(super) fn transformed(
    target: &mut Pixmap,
    mut img: Pixels<'_>,
    coarse: Option<Pixels<'_>>,
    frac: f32,
    m: [f64; 6],
    blend_mode: tiny_skia::BlendMode,
    anti_alias: bool,
) -> bool {
    let (iw, ih) = img.size();
    let (tw, th) = (i64::from(target.width()), i64::from(target.height()));
    if iw == 0 || ih == 0 || tw == 0 || th == 0 {
        return true;
    }
    if m.iter().any(|v| !v.is_finite()) {
        return false;
    }
    // Destination box of the picture, cut to the target.
    let corners = [
        (0.0, 0.0),
        (iw as f64, 0.0),
        (0.0, ih as f64),
        (iw as f64, ih as f64),
    ];
    let mut l = f64::INFINITY;
    let mut t = f64::INFINITY;
    let mut r = f64::NEG_INFINITY;
    let mut b = f64::NEG_INFINITY;
    for &(x, y) in &corners {
        let px = m[0] * x + m[2] * y + m[4];
        let py = m[1] * x + m[3] * y + m[5];
        l = l.min(px);
        t = t.min(py);
        r = r.max(px);
        b = b.max(py);
    }
    if !l.is_finite() || !t.is_finite() || !r.is_finite() || !b.is_finite() {
        return false;
    }
    let l = (l.floor() as i64).clamp(0, tw);
    let t = (t.floor() as i64).clamp(0, th);
    let r = (r.ceil() as i64).clamp(0, tw);
    let b = (b.ceil() as i64).clamp(0, th);
    if l >= r || t >= b {
        return true;
    }
    let coverage = if anti_alias {
        // Scan convert the actual quad once, in the clipped destination.
        // The filter samples the picture; the quad controls its coverage.
        let mut path = tiny_skia::PathBuilder::new();
        for (i, corner) in [0, 1, 3, 2].into_iter().enumerate() {
            let (x, y) = corners[corner];
            let px = (m[0] * x + m[2] * y + m[4] - l as f64) as f32;
            let py = (m[1] * x + m[3] * y + m[5] - t as f64) as f32;
            if i == 0 {
                path.move_to(px, py);
            } else {
                path.line_to(px, py);
            }
        }
        path.close();
        let (Some(path), Some(mut mask)) =
            (path.finish(), tiny_skia::Mask::new((r - l) as u32, (b - t) as u32))
        else {
            return false;
        };
        mask.fill_path(&path, tiny_skia::FillRule::Winding, true, tiny_skia::Transform::identity());
        Some(mask)
    } else {
        None
    };
    let mut mix = coarse.filter(|_| frac.is_finite() && frac > 0.02);
    let frac = if mix.is_some() { frac.clamp(0.0, 1.0) as f64 } else { 0.0 };
    let (cw, ch) = mix.as_ref().map(Pixels::size).unwrap_or((iw, ih));
    let det = m[0] * m[3] - m[1] * m[2];
    if !det.is_finite() || det.abs() < 1e-12 {
        return false;
    }
    let inv_det = 1.0 / det;
    let mut ok = true;
    {
        let data = target.data_mut();
        for py in t..b {
            if !ok {
                break;
            }
            for px in l..r {
                // Destination pixel centre back through the map.
                let dx = px as f64 + 0.5;
                let dy = py as f64 + 0.5;
                let rx = dx - m[4];
                let ry = dy - m[5];
                let sx = (m[3] * rx - m[2] * ry) * inv_det;
                let sy = (-m[1] * rx + m[0] * ry) * inv_det;
                if !sx.is_finite() || !sy.is_finite() {
                    ok = false;
                    break;
                }
                let cover = match &coverage {
                    Some(mask) => mask.data()[((py - t) * (r - l) + px - l) as usize],
                    None if sx >= 0.0 && sx < iw as f64 && sy >= 0.0 && sy < ih as f64 => 255,
                    None => 0,
                };
                if cover == 0 {
                    continue;
                }
                let sample = sample_mitchell_pair(
                    &mut img,
                    iw,
                    ih,
                    mix.as_mut(),
                    cw,
                    ch,
                    sx.clamp(0.5, iw as f64 - 0.5),
                    sy.clamp(0.5, ih as f64 - 0.5),
                    frac,
                );
                let Some(mut sample) = sample else {
                    ok = false;
                    break;
                };
                if cover < 255 {
                    for channel in &mut sample {
                        *channel = ((u16::from(*channel) * u16::from(cover) + 127) / 255) as u8;
                    }
                }
                if sample[3] == 0 {
                    continue;
                }
                let at = ((py as usize) * tw as usize + px as usize) * 4;
                let Some(dst) = data.get_mut(at..at + 4) else {
                    ok = false;
                    break;
                };
                if !composite(dst, sample, blend_mode) {
                    ok = false;
                    break;
                }
            }
        }
    }
    ok
}

/// Mitchell-Netravali sample of one location in `src`, and when
/// `coarse` is present the mix of that and the same location in the
/// coarser picture (picture pixels of `src`, so the coarser picture
/// is read at half the coordinates). `None` when a coordinate is not
/// a number. Past the edge the kernel's outside taps are dropped and
/// the rest renormalised, so the edge is the picture's own last
/// pixel, not a fade to nothing.
#[allow(clippy::too_many_arguments)]
fn sample_mitchell_pair(
    src: &mut Pixels<'_>,
    iw: i64,
    ih: i64,
    coarse: Option<&mut Pixels<'_>>,
    cw: i64,
    ch: i64,
    sx: f64,
    sy: f64,
    frac: f64,
) -> Option<[u8; 4]> {
    if !sx.is_finite() || !sy.is_finite() {
        return None;
    }
    let one = |source: &mut Pixels<'_>, w: i64, h: i64, cx: f64, cy: f64| -> Option<[f64; 4]> {
        let (image, [ox,oy]) = source.window(cx,cy)?;
        let data = image.data();
        let mut acc = [0.0f64; 4];
        let mut total = 0.0;
        for j in -2..=1 {
            for i in -2..=1 {
                // Mitchell taps sit at the four source pixels around
                // the location: centres at `floor` and the three
                // after, weights of the distance to each. A tap past
                // the edge is dropped, not clamped to the edge pixel,
                // so a turned picture has a clean edge rather than a
                // smeared one; the rest of the weights renormalise.
                let x = (cx + 0.5).floor() as i64 + i;
                let y = (cy + 0.5).floor() as i64 + j;
                let weight = mitchell_netravali(cx - (x as f64 + 0.5))
                    * mitchell_netravali(cy - (y as f64 + 0.5));
                if weight == 0.0 {
                    continue;
                }
                if x < 0 || y < 0 || x >= w || y >= h { continue; }
                let col = (x as usize).checked_sub(ox)?;
                let row = (y as usize).checked_sub(oy)?;
                if col >= image.width() as usize || row >= image.height() as usize { return None; }
                let at = (row * image.width() as usize + col) * 4;
                let px = data.get(at..at+4)?;
                total += weight;
                acc[0] += weight * f64::from(px[0]);
                acc[1] += weight * f64::from(px[1]);
                acc[2] += weight * f64::from(px[2]);
                acc[3] += weight * f64::from(px[3]);
            }
        }
        if total > 1e-12 {
            for a in &mut acc {
                *a /= total;
            }
        }
        Some(acc)
    };
    let fine = one(src, iw, ih, sx, sy)?;
    let mixed = if let Some(c) = coarse {
        // Both levels span the same bounds, including when the finer
        // level has an odd number of pixels.
        let cx = sx * cw as f64 / iw as f64;
        let cy = sy * ch as f64 / ih as f64;
        let coarser = one(c, cw, ch, cx, cy)?;
        let mut m = [0.0f64; 4];
        for k in 0..4 {
            m[k] = fine[k] * (1.0 - frac) + coarser[k] * frac;
        }
        m
    } else {
        fine
    };
    let a = (mixed[3] + 0.5).clamp(0.0, 255.0) as u8;
    Some([
        ((mixed[0] + 0.5).clamp(0.0, f64::from(a)) as u8).min(a),
        ((mixed[1] + 0.5).clamp(0.0, f64::from(a)) as u8).min(a),
        ((mixed[2] + 0.5).clamp(0.0, f64::from(a)) as u8).min(a),
        a,
    ])
}

/// How much a picture is supersampled on the way out: once (no extra
/// pixels), twice, or four times each side. Four times is sixteen
/// times the pixels of the finished picture, so it is a choice for a
/// short run or a small page, not a whole book.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Supersample {
    /// Draw at the size asked.
    #[default]
    Off,
    /// Draw at twice each side, average each square of four back down.
    X2,
    /// Draw at four times each side, average each square of sixteen.
    X4,
}

impl Supersample {
    /// The factor each side is drawn at: 1, 2 or 4.
    pub fn factor(self) -> u32 {
        match self {
            Self::Off => 1,
            Self::X2 => 2,
            Self::X4 => 4,
        }
    }

    /// The setting for a factor: 4 or more is four times, 2 or 3 is
    /// twice, anything else is once. A dialog may offer 3 as twice.
    pub fn from_factor(n: u8) -> Self {
        match n {
            4.. => Self::X4,
            2..=3 => Self::X2,
            _ => Self::Off,
        }
    }
}

/// The options of a render drawn `factor` times each side: the same
/// view, the same page, `factor` times the pixels and `factor` times
/// the zoom and origin, so the picture lands on `factor` times as
/// many pixels in each direction. `None` when a size or a coordinate
/// would pass what a number holds, or when `factor` is not 1, 2 or 4.
pub(crate) fn supersample_options(
    opts: &RenderOptions,
    factor: u32,
) -> Option<RenderOptions> {
    if !matches!(factor, 1 | 2 | 4) {
        return None;
    }
    if factor == 1 {
        return Some(opts.clone());
    }
    let width = opts.width.checked_mul(factor)?;
    let height = opts.height.checked_mul(factor)?;
    let f = f64::from(factor);
    let zoom = opts.view.zoom;
    let origin_x = opts.view.origin_x;
    let origin_y = opts.view.origin_y;
    if !zoom.is_finite() || !origin_x.is_finite() || !origin_y.is_finite() {
        return None;
    }
    let (zoom, origin_x, origin_y) = (zoom * f, origin_x * f, origin_y * f);
    if !zoom.is_finite() || !origin_x.is_finite() || !origin_y.is_finite() {
        return None;
    }
    let mut out = opts.clone();
    out.width = width;
    out.height = height;
    out.view.zoom = zoom;
    out.view.origin_x = origin_x;
    out.view.origin_y = origin_y;
    Some(out)
}

/// Average `src` down by a whole `factor` of 2 or 4: each destination
/// pixel the average of the `factor` by `factor` premultiplied pixels
/// above it. Leftover source rows and columns (a side not a multiple
/// of the factor) are dropped, so the finished picture is exactly
/// `width / factor` by `height / factor`. `None` for another factor,
/// or when the source is too small to leave a pixel.
///
/// Premultiplied channels are averaged as they are, which is the
/// correct average of a picture with clear and covered pixels. The
/// sum of a square plus half the count, shifted down, is the rounded
/// average with no division: a 2 by 2 square adds 2 and shifts 2, a
/// 4 by 4 adds 8 and shifts 4.
pub fn downsample_pixmap_box(src: &Pixmap, factor: u32) -> Option<Pixmap> {
    downsample_pixmap_box_until(src, factor, None)
}

pub(super) fn downsample_pixmap_box_until(
    src: &Pixmap,
    factor: u32,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<Pixmap> {
    if crate::is_cancelled(cancel) {
        return None;
    }
    let (sw, sh) = (src.width(), src.height());
    let (dw, dh) = match factor {
        2 => (sw / 2, sh / 2),
        4 => (sw / 4, sh / 4),
        _ => return None,
    };
    if dw == 0 || dh == 0 {
        return None;
    }
    let mut dst = Pixmap::new(dw, dh)?;
    let src_w = sw as usize;
    let dst_w = dw as usize;
    let src_data = src.data();
    let (half, shift) = if factor == 2 { (2u32, 2u32) } else { (8u32, 4u32) };
    let f = factor as usize;
    // Rows of the small picture, on several threads where there are
    // enough of them. Each destination row reads `factor` source rows
    // and does not touch its neighbours, so the pieces can be written
    // at once.
    crate::for_rows(dst.pixels_mut(), dst_w, cancel, &|y, line| {
        let y = y as usize;
        for (x, out) in line.iter_mut().enumerate() {
            let sx = x * f;
            let sy = y * f;
            let mut sum = [0u32; 4];
            for j in 0..f {
                let Some(row_at) = (sy + j)
                    .checked_mul(src_w)
                    .and_then(|at| at.checked_mul(4))
                else {
                    return;
                };
                let Some(row) = src_data.get(row_at..row_at + src_w * 4) else {
                    return;
                };
                for i in 0..f {
                    let at = (sx + i) * 4;
                    let Some(px) = row.get(at..at + 4) else {
                        return;
                    };
                    sum[0] += u32::from(px[0]);
                    sum[1] += u32::from(px[1]);
                    sum[2] += u32::from(px[2]);
                    sum[3] += u32::from(px[3]);
                }
            }
            // Premultiplied channels stay at or under alpha.
            let a = ((sum[3] + half) >> shift).min(255) as u8;
            let c = |s: u32| (((s + half) >> shift).min(u32::from(a)) as u8).min(a);
            if let Some(px) = PremultipliedColorU8::from_rgba(
                c(sum[0]),
                c(sum[1]),
                c(sum[2]),
                a,
            ) {
                *out = px;
            }
        }
    })?;
    Some(dst)
}

/// One strip of a supersampled export: rows `y0..y1` of the finished
/// picture, drawn as rows `y0 * s..y1 * s` of the `s` times picture
/// (`draw` of those scaled rows) and averaged back down. The whole
/// supersampled page is never in memory, one strip at a time, so a
/// 600 DPI export at four times still fits (#5925, #1404).
///
/// `draw` is [`crate::PageRowRenderer::rows`] of the scaled options
/// (or [`crate::render_page_rows`] of them). `s` of 1 draws the rows
/// as they are. `None` when the scaled rows cannot be drawn, or when
/// `y0 * s` would pass what a number holds.
pub(crate) fn ssaa_rows(
    s: u32,
    y0: u32,
    y1: u32,
    draw: impl FnOnce(u32, u32) -> Option<Pixmap>,
) -> Option<Pixmap> {
    if s <= 1 {
        return draw(y0, y1);
    }
    if !matches!(s, 2 | 4) {
        return None;
    }
    let (hy0, hy1) = (y0.checked_mul(s)?, y1.checked_mul(s)?);
    if hy1 <= hy0 {
        return None;
    }
    let hi = draw(hy0, hy1)?;
    downsample_pixmap_box(&hi, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture of one colour, `w` by `h`.
    fn flat(w: u32, h: u32, rgba: [u8; 4]) -> Pixmap {
        let mut p = Pixmap::new(w, h).expect("picture");
        let a = rgba[3];
        let px = PremultipliedColorU8::from_rgba(
            rgba[0].min(a),
            rgba[1].min(a),
            rgba[2].min(a),
            a,
        )
        .expect("colour");
        for cell in p.pixels_mut() {
            *cell = px;
        }
        p
    }

    fn identity() -> [f64; 6] {
        [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
    }

    /// #853: two pictures of one solid colour that meet on a whole
    /// pixel fill their two rectangles with that colour exactly, with
    /// no pale line where they meet. The filter's weights add to one,
    /// so a constant colour comes back bit for bit, edge pixels
    /// included (the edge source pixel is clamped and read again).
    #[test]
    fn solid_colour_upright_resample_is_bit_for_bit_with_no_seam() {
        let colour = [200, 0, 0, 255];
        let img = flat(7, 5, colour);
        // A 7 by 5 picture drawn at 3 halves to 2 (4.0 pixels on the
        // page): 14 by 10, not a whole multiple, so the filter reads
        // past the edge on every side.
        for (scale, dw, dh) in [
            (3.0, 21, 15),
            (2.0, 14, 10),
            (1.0, 7, 5),
            (0.9, 6, 4),
            (0.5, 3, 2),
            (0.4, 2, 2),
        ] {
            let mut target = flat(dw, dh, [255, 255, 255, 255]);
            let m = [scale, 0.0, 0.0, scale, 0.0, 0.0];
            let rect = tiny_skia::Rect::from_ltrb(
                0.0,
                0.0,
                dw as f32,
                dh as f32,
            )
            .expect("rect");
            let drew = resample_upright_fine(
                &mut target,
                &img,
                m,
                rect,
                tiny_skia::BlendMode::SourceOver,
            );
            assert!(drew, "scale={scale}");
            for (i, px) in target.data().chunks_exact(4).enumerate() {
                assert_eq!(
                    px,
                    colour,
                    "scale={scale} pixel {i} {:?}",
                    px
                );
            }
        }
    }

    /// Two red pictures side by side on a snapped boundary, drawn one
    /// after the other, leave no pale column between them.
    #[test]
    fn pictures_side_by_side_meet_without_a_seam() {
        let colour = [200, 0, 0, 255];
        let img = flat(8, 8, colour);
        let mut target = flat(16, 8, [255, 255, 255, 255]);
        let left = tiny_skia::Rect::from_ltrb(0.0, 0.0, 8.0, 8.0).expect("left");
        let right = tiny_skia::Rect::from_ltrb(8.0, 0.0, 16.0, 8.0).expect("right");
        for rect in [left, right] {
            let m = [1.0, 0.0, 0.0, 1.0, f64::from(rect.left()), 0.0];
            assert!(resample_upright_fine(
                &mut target,
                &img,
                m,
                rect,
                tiny_skia::BlendMode::SourceOver,
            ));
        }
        for (i, px) in target.data().chunks_exact(4).enumerate() {
            assert_eq!(px, colour, "pixel {i} at x={}", i % 16);
        }
    }

    /// Half covered pictures of one colour average to that colour at
    /// half the coverage, still with no seam, because the weights of
    /// each destination pixel still add to one.
    #[test]
    fn translucent_solid_colour_keeps_its_coverage_without_a_seam() {
        let colour = [100, 50, 0, 128];
        let img = flat(6, 6, colour);
        let mut target = flat(12, 6, [0, 0, 0, 0]);
        let m = [2.0, 0.0, 0.0, 2.0, 0.0, 0.0];
        let rect = tiny_skia::Rect::from_ltrb(0.0, 0.0, 12.0, 6.0).expect("rect");
        assert!(resample_upright_fine(
            &mut target,
            &img,
            m,
            rect,
            tiny_skia::BlendMode::SourceOver,
        ));
        for px in target.data().chunks_exact(4) {
            assert_eq!(px, colour);
        }
    }

    /// Mitchell at enlargement: a step edge is smoothed over a couple
    /// of pixels, not a hard stair, and not a wide blur either.
    #[test]
    fn mitchell_magnification_smooths_a_step_without_ringing() {
        // Left half black, right half white, drawn 4 times as wide.
        let mut img = Pixmap::new(8, 4).expect("picture");
        for (i, px) in img.data_mut().chunks_exact_mut(4).enumerate() {
            let x = (i % 8) as u8;
            let v = if x < 4 { 0 } else { 255 };
            px.copy_from_slice(&[v, v, v, 255]);
        }
        let mut target = Pixmap::new(32, 16).expect("target");
        target.fill(tiny_skia::Color::from_rgba8(0, 0, 0, 255));
        let m = [4.0, 0.0, 0.0, 4.0, 0.0, 0.0];
        let rect = tiny_skia::Rect::from_ltrb(0.0, 0.0, 32.0, 16.0).expect("rect");
        assert!(resample_upright_fine(
            &mut target,
            &img,
            m,
            rect,
            tiny_skia::BlendMode::SourceOver,
        ));
        // Along the middle row, the step sits at x = 16. A pixel or
        // two either side is between black and white; nothing is
        // darker than black or brighter than white (no ringing), and
        // the step is not a single hard column.
        let row = 8;
        let at = |x: usize| -> [u8; 3] {
            let px = &target.data()[((row * 32) + x) * 4..][..3];
            [px[0], px[1], px[2]]
        };
        assert!(at(10)[0] < 10, "left of the step {:?}", at(10));
        assert!(at(22)[0] > 245, "right of the step {:?}", at(22));
        let mid = at(16)[0];
        assert!(mid > 40 && mid < 215, "middle of the step {mid}");
        for x in 0..32 {
            let [r, g, b] = at(x);
            assert_eq!([g, b], [r, r], "unexpected colour at {x}");
            assert_eq!(target.data()[(row * 32 + x) * 4 + 3], 255, "lost opacity at {x}");
        }
        // The step takes more than one pixel and less than eight.
        let mut change = 0;
        for x in 1..32 {
            if (i32::from(at(x)[0]) - i32::from(at(x - 1)[0])).abs() > 8 {
                change += 1;
            }
        }
        assert!(change >= 2 && change <= 8, "step width {change}");
    }

    /// Lanczos at shrink: a fine checker drawn much smaller comes out
    /// an even mid grey, not a moire of leftover squares, and a solid
    /// picture stays solid (the previous test covers that).
    #[test]
    fn lanczos_minification_of_a_checker_is_an_even_grey() {
        let mut img = Pixmap::new(64, 64).expect("picture");
        for (i, px) in img.data_mut().chunks_exact_mut(4).enumerate() {
            let (x, y) = ((i % 64) as u8, (i / 64) as u8);
            let v = if (x / 2 + y / 2) % 2 == 0 { 255 } else { 0 };
            px.copy_from_slice(&[v, v, v, 255]);
        }
        let mut target = Pixmap::new(8, 8).expect("target");
        let m = [0.125, 0.0, 0.0, 0.125, 0.0, 0.0];
        let rect = tiny_skia::Rect::from_ltrb(0.0, 0.0, 8.0, 8.0).expect("rect");
        assert!(resample_upright_fine(
            &mut target,
            &img,
            m,
            rect,
            tiny_skia::BlendMode::SourceOver,
        ));
        // Each output pixel covers a 8 by 8 block of the checker, four
        // light and four dark squares, so about half the light. The
        // mean should sit near the middle, and no output pixel should
        // stay at either end (a moire would leave some nearly black or
        // nearly white).
        let mut lo = 255.0_f64;
        let mut hi = 0.0_f64;
        let mut mean = 0.0;
        for px in target.data().chunks_exact(4) {
            let v = f64::from(px[0]);
            lo = lo.min(v);
            hi = hi.max(v);
            mean += v / 64.0;
        }
        assert!((mean - 127.5).abs() < 20.0, "mean {mean}");
        assert!(lo > 40.0, "a nearly black leftover {lo}");
        assert!(hi < 215.0, "a nearly white leftover {hi}");
    }

    /// A turned picture of one colour fills its inside with that
    /// colour, and the trilinear mix of two levels of such a picture
    /// is the same colour (the mix of two constants).
    #[test]
    fn transformed_solid_and_mip_mix_stay_solid() {
        let colour = [30, 140, 200, 255];
        let img = flat(16, 16, colour);
        let coarse = flat(8, 8, colour);
        // A 45-degree turn, drawn into a 24 by 24 target.
        let c = std::f64::consts::FRAC_1_SQRT_2;
        let m = [c, c, -c, c, 4.0, -2.0];
        for anti_alias in [false, true] {
            let mut target = Pixmap::new(24, 24).expect("target");
            assert!(resample_transformed_bicubic(
                &mut target,
                &img,
                Some(&coarse),
                0.5,
                m,
                tiny_skia::BlendMode::SourceOver,
                anti_alias,
            ));
            // Source centre (8, 8) maps to (4, 9.31). The top-left
            // destination pixel only touches the quad at its corner.
            let mid = &target.data()[((9 * 24) + 4) * 4..][..4];
            assert_eq!(mid, colour, "middle {mid:?}");
            assert_eq!(&target.data()[..4], &[0, 0, 0, 0]);
            assert_eq!(
                target.pixels().iter().any(|p| (1..255).contains(&p.alpha())),
                anti_alias
            );
        }
    }

    /// `bitmap_lod` at a whole number of halves takes that level and
    /// no mix; between two levels it names the next coarser one and
    /// how much of it; at and above half a pixel it stays at level 0.
    #[test]
    fn bitmap_lod_picks_the_level_and_the_fraction() {
        let max = 12;
        // Enlarged, and at its own size: level 0, no mix.
        for scale in [4.0, 2.0, 1.0, 0.5, 0.6] {
            let m = Affine::new([scale, 0.0, 0.0, scale, 0.0, 0.0]);
            assert_eq!(
                bitmap_lod(m, max),
                (0, None),
                "scale={scale}"
            );
        }
        // A quarter: level 1 exactly, no mix (the fraction is 0).
        let m = Affine::new([0.25, 0.0, 0.0, 0.25, 0.0, 0.0]);
        assert_eq!(bitmap_lod(m, max), (1, None));
        // An eighth: level 2 exactly.
        let m = Affine::new([0.125, 0.0, 0.0, 0.125, 0.0, 0.0]);
        assert_eq!(bitmap_lod(m, max), (2, None));
        // Between level 1 and 2: scale 0.2, lod = log2(2.5) about 1.32.
        let m = Affine::new([0.2, 0.0, 0.0, 0.2, 0.0, 0.0]);
        let (base, mix) = bitmap_lod(m, max);
        assert_eq!(base, 1);
        let Some((coarse, frac)) = mix else {
            panic!("expected a mix at scale 0.2");
        };
        assert_eq!(coarse, 2);
        assert!((0.2..=0.45).contains(&frac), "frac {frac}");
        // Not a number, or a zero map: level 0, no mix.
        let bad = Affine::new([0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(bitmap_lod(bad, max), (0, None));
        let turned = Affine::new([0.0, 0.3, -0.3, 0.0, 0.0, 0.0]);
        // The quarter-turn changes neither the level nor the mix.
        assert_eq!(bitmap_lod(turned, max), bitmap_lod(Affine::scale(0.3), max));
        let (base, mix) = bitmap_lod(turned, max);
        assert_eq!(base, 0);
        assert!((mix.expect("coarser level").1 - (0.5_f32 / 0.3).log2()).abs() < 1e-6);
        // Deepest level held: the fraction cannot ask for a level past
        // `max_level`.
        let tiny = Affine::new([1e-6, 0.0, 0.0, 1e-6, 0.0, 0.0]);
        let (base, mix) = bitmap_lod(tiny, 4);
        assert_eq!(base, 4);
        assert_eq!(mix, None);
    }

    /// Two levels of one solid colour mix to that colour; a weight of
    /// 0 or 1 hands back one of the two pictures; unlike sizes are
    /// refused.
    #[test]
    fn blend_mip_keeps_a_constant_colour_and_refuses_other_sizes() {
        let fine = flat(8, 8, [10, 20, 30, 255]);
        let coarse = flat(8, 8, [10, 20, 30, 255]);
        for w in [0.0, 0.25, 0.5, 0.75, 1.0] {
            let mixed = blend_mip_pixmaps(&fine, &coarse, w).expect("mixed");
            for px in mixed.data().chunks_exact(4) {
                assert_eq!(px, [10, 20, 30, 255], "weight {w}");
            }
        }
        let other = flat(4, 8, [0, 0, 0, 0]);
        assert!(blend_mip_pixmaps(&fine, &other, 0.5).is_none());
        // Half way between two different greys is the middle grey.
        let dark = flat(8, 8, [0, 0, 0, 255]);
        let light = flat(8, 8, [100, 100, 100, 255]);
        let mixed = blend_mip_pixmaps(&dark, &light, 0.5).expect("mixed");
        for px in mixed.data().chunks_exact(4) {
            assert_eq!(px, [50, 50, 50, 255]);
        }
    }

    /// Exact 2 by 2 and 4 by 4 averages, including a leftover row or
    /// column dropped, and premultiplied clear pixels averaged as
    /// premultiplied (a half covered black next to a clear pixel is a
    /// quarter covered black, not a half covered grey).
    #[test]
    fn box_downsample_is_the_exact_average() {
        // Each 2 by 2 square of a ramp: the destination pixel is the
        // average of the four source pixels of that square.
        let mut src = Pixmap::new(8, 6).expect("source");
        for (i, px) in src.data_mut().chunks_exact_mut(4).enumerate() {
            let (x, y) = (i % 8, i / 8);
            px.copy_from_slice(&[(x * 30) as u8, (y * 40) as u8, 7, 255]);
        }
        let dst = downsample_pixmap_box(&src, 2).expect("2x");
        assert_eq!(dst.width(), 4);
        assert_eq!(dst.height(), 3);
        let byte = |p: &Pixmap, x: usize, y: usize, c: usize| -> u8 {
            p.data()[(y * p.width() as usize + x) * 4 + c]
        };
        for y in 0..3usize {
            for x in 0..4usize {
                // The four source pixels of this destination pixel.
                let (sx, sy) = (x * 2, y * 2);
                let average = |c: usize| -> u8 {
                    let s = u32::from(byte(&src, sx, sy, c))
                        + u32::from(byte(&src, sx + 1, sy, c))
                        + u32::from(byte(&src, sx, sy + 1, c))
                        + u32::from(byte(&src, sx + 1, sy + 1, c));
                    ((s + 2) >> 2) as u8
                };
                assert_eq!(byte(&dst, x, y, 0), average(0), "red {x},{y}");
                assert_eq!(byte(&dst, x, y, 1), average(1), "green {x},{y}");
                assert_eq!(byte(&dst, x, y, 2), average(2), "blue {x},{y}");
                assert_eq!(byte(&dst, x, y, 3), 255);
            }
        }
        // A 4 by 4 average of a constant is that constant.
        let src = flat(12, 12, [80, 160, 40, 255]);
        let dst = downsample_pixmap_box(&src, 4).expect("4x");
        assert_eq!(dst.width(), 3);
        assert_eq!(dst.height(), 3);
        for px in dst.data().chunks_exact(4) {
            assert_eq!(px, [80, 160, 40, 255]);
        }
        // Leftover source pixels are dropped: a 7 by 7 picture down 2
        // is 3 by 3, not 4 by 4.
        let src = flat(7, 7, [1, 2, 3, 4]);
        let dst = downsample_pixmap_box(&src, 2).expect("7x7");
        assert_eq!(dst.width(), 3);
        assert_eq!(dst.height(), 3);
        for px in dst.data().chunks_exact(4) {
            assert_eq!(px, [1, 2, 3, 4]);
        }
        // Premultiplied: half covered black and clear average to a
        // quarter covered black, not a half covered grey.
        let mut src = Pixmap::new(2, 2).expect("source");
        src.data_mut().copy_from_slice(&[
            0, 0, 0, 128, 0, 0, 0, 0, //
            0, 0, 0, 0, 0, 0, 0, 0,
        ]);
        let dst = downsample_pixmap_box(&src, 2).expect("premultiplied");
        assert_eq!(&dst.data()[..4], &[0, 0, 0, 32]);
        // Another factor, or a picture too small, is refused.
        assert!(downsample_pixmap_box(&src, 3).is_none());
        assert!(downsample_pixmap_box(&src, 0).is_none());
        let tiny = flat(1, 1, [0, 0, 0, 0]);
        assert!(downsample_pixmap_box(&tiny, 2).is_none());
    }

    /// Two triangles that meet on the diagonal, downsampled 2 times:
    /// the seam between them is the average of the two colours along
    /// the shared diagonal, not a hard leftover of one triangle in the
    /// other's pixels, and not a pale line of nothing.
    #[test]
    fn box_downsample_softens_a_conflation_seam() {
        // Left of the diagonal red, right of it blue, on a 16 by 16
        // picture. Down 2, each output pixel covers a 2 by 2 block; a
        // block the diagonal crosses is a mix of red and blue, not
        // pure red or pure blue next to a one-pixel gap.
        let mut src = Pixmap::new(16, 16).expect("source");
        for (i, px) in src.data_mut().chunks_exact_mut(4).enumerate() {
            let (x, y) = (i % 16, i / 16);
            if x <= y {
                px.copy_from_slice(&[200, 0, 0, 255]);
            } else {
                px.copy_from_slice(&[0, 0, 200, 255]);
            }
        }
        let dst = downsample_pixmap_box(&src, 2).expect("2x");
        assert_eq!(dst.width(), 8);
        assert_eq!(dst.height(), 8);
        let mut pure_red = 0;
        let mut pure_blue = 0;
        let mut mixed = 0;
        for px in dst.data().chunks_exact(4) {
            if px[0] == 200 && px[2] == 0 {
                pure_red += 1;
            } else if px[2] == 200 && px[0] == 0 {
                pure_blue += 1;
            } else {
                mixed += 1;
            }
        }
        // The diagonal of 16 pixels becomes about 8 mixed output
        // pixels; the two halves stay their own colours.
        assert!(pure_red >= 20, "red {pure_red}");
        assert!(pure_blue >= 20, "blue {pure_blue}");
        assert!(mixed >= 4 && mixed <= 12, "mixed {mixed}");
        // No pixel is a blend with nothing (a pale seam): every pixel
        // is fully covered.
        for px in dst.data().chunks_exact(4) {
            assert_eq!(px[3], 255);
        }
    }

    /// Supersample factors round-trip, and the scaled options are the
    /// same render at `factor` times the pixels, zoom and origin.
    #[test]
    fn supersample_options_scale_the_view() {
        assert_eq!(Supersample::default(), Supersample::Off);
        assert_eq!(Supersample::Off.factor(), 1);
        assert_eq!(Supersample::X2.factor(), 2);
        assert_eq!(Supersample::X4.factor(), 4);
        assert_eq!(Supersample::from_factor(1), Supersample::Off);
        assert_eq!(Supersample::from_factor(2), Supersample::X2);
        assert_eq!(Supersample::from_factor(3), Supersample::X2);
        assert_eq!(Supersample::from_factor(4), Supersample::X4);
        assert_eq!(Supersample::from_factor(8), Supersample::X4);
        assert_eq!(Supersample::from_factor(0), Supersample::Off);

        let mut opts = RenderOptions::default();
        opts.width = 800;
        opts.height = 600;
        opts.view.zoom = 3.5;
        opts.view.origin_x = 12.0;
        opts.view.origin_y = -40.0;
        let big = supersample_options(&opts, 2).expect("2x options");
        assert_eq!(big.width, 1600);
        assert_eq!(big.height, 1200);
        assert!((big.view.zoom - 7.0).abs() < 1e-12);
        assert!((big.view.origin_x - 24.0).abs() < 1e-12);
        assert!((big.view.origin_y + 80.0).abs() < 1e-12);
        // stretch_y is a ratio and stays.
        assert!((big.view.stretch_y - opts.view.stretch_y).abs() < 1e-12);
        let huge = supersample_options(&opts, 4).expect("4x options");
        assert_eq!(huge.width, 3200);
        assert_eq!(huge.height, 2400);
        assert!((huge.view.zoom - 14.0).abs() < 1e-12);
        // Once is the same options. Another factor is refused.
        let same = supersample_options(&opts, 1).expect("1x");
        assert_eq!(same.width, 800);
        assert!(supersample_options(&opts, 3).is_none());
        // A size that would pass 32 bits is refused rather than
        // wrapped round.
        opts.width = u32::MAX;
        assert!(supersample_options(&opts, 2).is_none());
    }

    /// A strip of a supersampled page is the average of the scaled
    /// rows of that strip, and two strips together are the same as one
    /// strip of the whole page: a 600 DPI export at 2x or 4x never
    /// needs the whole supersampled page in memory.
    #[test]
    fn ssaa_rows_average_a_strip_without_the_whole_page() {
        let colour = [90, 120, 150, 255];
        // The scaled draw, as a picture of one colour `s` times as
        // tall as the finished rows asked for. A real draw would
        // render only those rows; the helper only needs the strip.
        let scaled = |w: u32, h: u32| -> Option<Pixmap> { Some(flat(w, h, colour)) };
        // Two strips of 6 finished rows, each from 12 scaled rows.
        let first = ssaa_rows(2, 0, 6, |y0, y1| scaled(16, y1 - y0)).expect("first");
        assert_eq!(first.width(), 8);
        assert_eq!(first.height(), 6);
        for px in first.data().chunks_exact(4) {
            assert_eq!(px, colour);
        }
        let second = ssaa_rows(2, 6, 12, |y0, y1| scaled(16, y1 - y0)).expect("second");
        assert_eq!(second.width(), 8);
        assert_eq!(second.height(), 6);
        for px in second.data().chunks_exact(4) {
            assert_eq!(px, colour);
        }
        // The whole page in one strip is the same 8 by 12 picture.
        let whole = ssaa_rows(2, 0, 12, |y0, y1| scaled(16, y1 - y0)).expect("whole");
        assert_eq!(whole.width(), 8);
        assert_eq!(whole.height(), 12);
        assert_eq!(whole.data()[..first.data().len()], first.data()[..]);
        assert_eq!(
            whole.data()[first.data().len()..],
            second.data()[..]
        );
        // Four times: 4 by 4 of a constant is that constant, 3 by 2.
        let four = ssaa_rows(4, 0, 2, |y0, y1| scaled(12, y1 - y0)).expect("4x");
        assert_eq!(four.width(), 3);
        assert_eq!(four.height(), 2);
        for px in four.data().chunks_exact(4) {
            assert_eq!(px, colour);
        }
        // Once is a pass through of the rows asked for.
        let plain = ssaa_rows(1, 2, 5, |y0, y1| {
            Some(flat(4, y1 - y0, [1, 2, 3, 4]))
        })
        .expect("plain");
        assert_eq!(plain.width(), 4);
        assert_eq!(plain.height(), 3);
        // A factor that is not 2 or 4 is refused.
        assert!(ssaa_rows(3, 0, 4, |_, _| None).is_none());
        // A row count that would pass 32 bits when scaled is refused.
        assert!(ssaa_rows(4, u32::MAX / 2, u32::MAX / 2 + 1, |_, _| None).is_none());
    }

    /// `mip_for_minify` keeps the level's own scale at or above 0.375,
    /// so a Lanczos kernel there has a bounded number of taps.
    #[test]
    fn mip_for_minify_stays_above_the_nyquist_floor() {
        let max = 12;
        assert_eq!(mip_for_minify(2.0, max), 0);
        assert_eq!(mip_for_minify(1.0, max), 0);
        assert_eq!(mip_for_minify(0.8, max), 0);
        assert_eq!(mip_for_minify(0.75, max), 0);
        // 0.75 / 0.5 = 1.5, whose log2 is about 0.58, floor 0: still
        // level 0, own scale 0.5 (the floor of 0.375).
        assert_eq!(mip_for_minify(0.5, max), 0);
        // 0.375: 0.75 / 0.375 = 2, log2 = 1, level 1, own scale 0.75.
        assert_eq!(mip_for_minify(0.375, max), 1);
        assert_eq!(mip_for_minify(0.375, 0), 0);
        // Heavy shrink still stops at the deepest level kept.
        assert_eq!(mip_for_minify(1e-6, max), 12);
        assert_eq!(mip_for_minify(1e-6, 0), 0);
        assert_eq!(mip_for_minify(0.0, max), 0);
        // Own scale of the chosen level is in [0.375, 0.75).
        for scale in [0.4, 0.2, 0.1, 0.05, 0.01] {
            let level = mip_for_minify(scale, max);
            let own = scale * (1u64 << level) as f64;
            assert!(
                (0.375..0.8).contains(&own),
                "scale={scale} level={level} own={own}"
            );
        }
    }

    /// A blend mode a picture is not drawn with is refused, so the
    /// caller draws it the ordinary way rather than a wrong colour.
    #[test]
    fn other_blend_modes_are_refused() {
        let img = flat(4, 4, [200, 0, 0, 255]);
        let mut target = flat(4, 4, [255, 255, 255, 255]);
        let before = target.clone();
        let m = identity();
        let rect = tiny_skia::Rect::from_ltrb(0.0, 0.0, 4.0, 4.0).expect("rect");
        assert!(!resample_upright_fine(
            &mut target,
            &img,
            m,
            rect,
            tiny_skia::BlendMode::Overlay,
        ));
        assert_eq!(target.data(), before.data());
        // Multiply of red onto white is red (white is the identity of
        // multiply), of red onto red is red.
        let mut target = flat(4, 4, [255, 255, 255, 255]);
        assert!(resample_upright_fine(
            &mut target,
            &img,
            m,
            rect,
            tiny_skia::BlendMode::Multiply,
        ));
        for px in target.data().chunks_exact(4) {
            assert_eq!(px, [200, 0, 0, 255]);
        }
    }

    /// A destination rectangle past the target clips to nothing and
    /// still counts as drawn; a map that is not a number is refused.
    #[test]
    fn empty_rect_is_drawn_and_a_bad_map_is_refused() {
        let img = flat(4, 4, [1, 2, 3, 4]);
        let mut target = flat(8, 8, [0, 0, 0, 0]);
        let off = tiny_skia::Rect::from_ltrb(100.0, 100.0, 104.0, 104.0).expect("off");
        assert!(resample_upright_fine(
            &mut target,
            &img,
            identity(),
            off,
            tiny_skia::BlendMode::SourceOver,
        ));
        let bad = [f64::NAN, 0.0, 0.0, 1.0, 0.0, 0.0];
        let here = tiny_skia::Rect::from_ltrb(0.0, 0.0, 4.0, 4.0).expect("here");
        assert!(!resample_upright_fine(
            &mut target,
            &img,
            bad,
            here,
            tiny_skia::BlendMode::SourceOver,
        ));
        // A turned map is not an upright resample.
        let turned = [0.0, 1.0, -1.0, 0.0, 0.0, 0.0];
        assert!(!resample_upright_fine(
            &mut target,
            &img,
            turned,
            here,
            tiny_skia::BlendMode::SourceOver,
        ));
    }

    #[test]
    fn reused_filter_buffer_keeps_a_partial_last_strip() {
        let mut src = Pixmap::new(131, 5).unwrap();
        for (i, px) in src.data_mut().chunks_exact_mut(4).enumerate() {
            let a = (i % 193) as u8;
            px.copy_from_slice(&[a, a / 2, 0, a]);
        }
        let mut dst = Pixmap::new(131, 5).unwrap();
        let rect = tiny_skia::Rect::from_xywh(0., 0., 131., 5.).unwrap();
        assert!(resample_upright_fine(&mut dst, &src, [1., 0., 0., 1., 0., 0.],
            rect, tiny_skia::BlendMode::SourceOver));
        let mut reference = Pixmap::new(131, 5).unwrap();
        for (left, width) in [(0., 64.), (64., 64.), (128., 3.)] {
            let clip = tiny_skia::Rect::from_xywh(left, 0., width, 5.).unwrap();
            assert!(resample_upright_fine(&mut reference, &src, identity(),
                clip, tiny_skia::BlendMode::SourceOver));
        }
        assert_eq!(dst.data(), reference.data());
    }

    #[test]
    fn cropped_band_upright_resample_matches_full_target() {
        let mut src = Pixmap::new(32, 32).expect("src");
        for (i, px) in src.data_mut().chunks_exact_mut(4).enumerate() {
            let v = ((i * 37) % 255) as u8;
            px.copy_from_slice(&[v, 255 - v, (v / 2), 255]);
        }
        let mut full = Pixmap::new(24, 24).expect("full");
        let m = [0.75, 0.0, 0.0, 0.75, 0.0, 0.0];
        let full_rect = tiny_skia::Rect::from_ltrb(0.0, 0.0, 24.0, 24.0).expect("rect");
        assert!(resample_upright_fine(
            &mut full,
            &src,
            m,
            full_rect,
            tiny_skia::BlendMode::SourceOver,
        ));
        let band_y = 8u32;
        let band_h = 8u32;
        let mut band = Pixmap::new(24, band_h).expect("band");
        let band_m = [0.75, 0.0, 0.0, 0.75, 0.0, -f64::from(band_y)];
        let band_rect = tiny_skia::Rect::from_ltrb(0.0, -(band_y as f32), 24.0, 24.0 - band_y as f32).expect("band rect");
        assert!(resample_upright_fine(
            &mut band,
            &src,
            band_m,
            band_rect,
            tiny_skia::BlendMode::SourceOver,
        ));
        let row_bytes = 24usize * 4;
        let y0 = band_y as usize;
        let y1 = (band_y + band_h) as usize;
        assert_eq!(
            band.data(),
            &full.data()[y0 * row_bytes..y1 * row_bytes]
        );
    }
}
