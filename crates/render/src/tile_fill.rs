//! Tile-local conversion for plain, explicitly closed fills.
//!
//! A run of segments whose control hulls all lie in a common exterior
//! half-plane can be replaced by a chord in that same half-plane. The
//! loop between the two has zero winding inside the tile, so this also
//! preserves holes and the parity of crossings. Near the tile (including
//! its halo), all commands and coordinates still reach the same rasterizer.

use super::{Affine, BezPath, PathBuilder, PathEl, Point, SkPath};

const MIN_ELEMENTS: usize = 256;
const EDGE_GUARD: f64 = 8.0;
const COORD_LIMIT: f64 = 4096.0;

#[inline]
fn exterior_sides(p: Point, w: f64, h: f64) -> u8 {
    ((p.y < -EDGE_GUARD) as u8)
        | (((p.y > h + EDGE_GUARD) as u8) << 1)
        | (((p.x < -EDGE_GUARD) as u8) << 2)
        | (((p.x > w + EDGE_GUARD) as u8) << 3)
}

/// Failure (including an empty reduced path) asks the caller to use the
/// ordinary converter. Keep the result local to this raster target.
pub(super) fn path_for_fill(
    path: &BezPath,
    page: Affine,
    screen: Affine,
    width: u32,
    height: u32,
) -> Option<SkPath> {
    if path.elements().len() < MIN_ELEMENTS {
        return None;
    }
    let (w, h) = (f64::from(width), f64::from(height));
    let mut b = PathBuilder::new();
    let mut cur = 0;
    let mut pending: Option<(u8, Point)> = None;
    let mut open = false;

    // The target includes the raster halo. EDGE_GUARD leaves additional
    // room for AA/fixed-point conversion. Extreme inputs use to_sk_path.
    let project = |p: Point| {
        // Keep the two operations in the same order as the normal path.
        let q = screen * (page * p);
        (q.is_finite() && q.x.abs() < COORD_LIMIT && q.y.abs() < COORD_LIMIT).then_some(q)
    };
    let flush = |b: &mut PathBuilder, pending: &mut Option<(u8, Point)>| {
        if let Some((_, end)) = pending.take() {
            b.line_to(end.x as f32, end.y as f32);
        }
    };
    for &el in path.elements() {
        let (cs, q) = match el {
            PathEl::MoveTo(p) => {
                if open {
                    return None;
                }
                let p = project(p)?;
                b.move_to(p.x as f32, p.y as f32);
                cur = exterior_sides(p, w, h);
                open = true;
                continue;
            }
            PathEl::ClosePath => {
                if !open {
                    return None;
                }
                flush(&mut b, &mut pending);
                b.close();
                open = false;
                continue;
            }
            PathEl::LineTo(p) => ([None, None], project(p)?),
            PathEl::QuadTo(c, p) => ([Some(project(c)?), None], project(p)?),
            PathEl::CurveTo(c, d, p) => ([Some(project(c)?), Some(project(d)?)], project(p)?),
        };
        if !open {
            return None;
        }
        let q_mask = exterior_sides(q, w, h);
        let outside = cs
            .iter()
            .flatten()
            .fold(cur & q_mask, |m, &p| m & exterior_sides(p, w, h));
        cur = q_mask;
        if outside != 0 {
            if let Some((m, p)) = pending.as_mut() {
                let common = *m & outside;
                if common != 0 {
                    *m = common;
                    *p = q;
                    continue;
                }
            }
            flush(&mut b, &mut pending);
            pending = Some((outside, q));
            continue;
        }
        flush(&mut b, &mut pending);
        match cs {
            [Some(c), Some(d)] => b.cubic_to(
                c.x as f32, c.y as f32, d.x as f32, d.y as f32, q.x as f32, q.y as f32,
            ),
            [Some(c), None] => b.quad_to(c.x as f32, c.y as f32, q.x as f32, q.y as f32),
            _ => b.line_to(q.x as f32, q.y as f32),
        }
    }
    if open {
        return None;
    }
    b.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::{Color, FillRule, Paint, Pixmap, Transform};

    #[test]
    fn preserves_filled_pixels_near_tiles() {
        for case in 0..99 {
            let mut path = BezPath::new();
            let segments = match case {
                0..26 => 1200,
                98 => 16_543,
                _ => 336,
            };
            for ring in 0..=case % 3 {
                let cx = 122.
                    + (case as f64 % 5. - 2.) * 79.
                    + if (80..98).contains(&case) { 500. } else { 0. };
                let cy = 128.
                    + (case as f64 % 7. - 3.) * 43.
                    + if (70..80).contains(&case) { -500. } else { 0. };
                let radius = (45. + (case % 13) as f64 * 26.) / (ring as f64 + 1.);
                let direction = if (case + ring) % 2 == 0 { 1. } else { -1. };
                let variation = if case % 11 == 0 { 1.3 } else { 0.1 };
                let point = |j: f64| {
                    let a = direction * j * std::f64::consts::TAU / f64::from(segments);
                    let r = radius * (1. + variation * (a * (17. + (case % 7) as f64)).sin());
                    (cx + r * a.cos(), cy + r * a.sin() * 0.92)
                };
                path.move_to(point(0.));
                for j in 1..segments {
                    let j = f64::from(j);
                    match case % 5 {
                        0 => path.line_to(point(j)),
                        1 => path.quad_to(point(j - 0.5), point(j)),
                        _ => path.curve_to(point(j - 2. / 3.), point(j - 1. / 3.), point(j)),
                    }
                }
                path.close_path();
            }
            let page = Affine::translate((0.087, -0.019)) * Affine::rotate(case as f64 * 0.025);
            let screen = Affine::translate((0.23, 0.007)) * Affine::scale(1.002);
            let original = crate::to_sk_path(&(screen * (page * &path))).unwrap();
            let reduced =
                path_for_fill(&path, page, screen, 288, 288).expect("eligible closed path");
            for aa in [true, false] {
                for rule in [FillRule::Winding, FillRule::EvenOdd] {
                    let mut expected = Pixmap::new(288, 288).unwrap();
                    expected.fill(Color::from_rgba8(131, 89, 223, 247));
                    let mut actual = expected.clone();
                    let mut paint = Paint::default();
                    paint.set_color_rgba8(7, 237, 99, 255);
                    paint.anti_alias = aa;
                    for (dst, p) in [(&mut expected, &original), (&mut actual, &reduced)] {
                        dst.fill_path(p, &paint, rule, Transform::identity(), None);
                    }
                    assert!(
                        expected.data() == actual.data(),
                        "case {case}, AA={aa}, {rule:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn leaves_unsupported_paths_to_normal_conversion() {
        let convert = |p: &BezPath| path_for_fill(p, Affine::IDENTITY, Affine::IDENTITY, 288, 288);
        let mut p = BezPath::new();
        p.move_to((23., 10.));
        p.line_to((50., 75.));
        let mut short = p.clone();
        short.close_path();
        assert!(convert(&short).is_none());
        for i in 0..256 {
            p.line_to((f64::from(i), 65.));
        }
        let mut closed = p.clone();
        closed.close_path();
        assert!(convert(&closed).is_some());
        let mut mixed = p.clone();
        mixed.move_to((30., 40.));
        mixed.line_to((44., 47.));
        mixed.close_path();
        assert!(convert(&p).is_none());
        assert!(convert(&mixed).is_none());
        p.line_to((4097., 10.));
        p.close_path();
        assert!(convert(&p).is_none());
    }
}
