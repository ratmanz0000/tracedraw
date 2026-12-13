//! Options > Tools > Zoom/Pan > "Draw long curves simplified while the
//! view moves" (#4925): off at first. On, the quick pictures drawn while
//! the view pans or zooms draw each curve of many segments without
//! smoothing its edges (a fraction of the time on pages of hundreds of
//! long curves) and as short straight pieces a little coarser than the
//! full drawing would, its nodes, joins and ends kept where they are. Once the view rests the
//! page is drawn again at full quality; exports, prints and the rested
//! picture never use it.

use tracedraw_core::geometry::{Affine, BezPath, PathEl};

static ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turn the simplified long curves on or off.
pub fn set_quick_curves(on: bool) {
    ON.store(on, std::sync::atomic::Ordering::Relaxed);
}

thread_local! {
    /// On for renders on this thread only, whatever the option says.
    static HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether long curves are drawn simplified in the quick pictures.
pub fn quick_curves() -> bool {
    ON.load(std::sync::atomic::Ordering::Relaxed) || HERE.with(|h| h.get())
}

/// `f` with the simplified curves on for renders on this thread only
/// (the tests and the timing check).
pub fn with_quick_curves_here<T>(f: impl FnOnce() -> T) -> T {
    HERE.with(|h| h.set(true));
    let out = f();
    HERE.with(|h| h.set(false));
    out
}

/// A path with at least this many curved segments counts as long.
pub(crate) const LONG_CURVES: usize = 48;

/// How far a straight piece may stray from the curve, in screen pixels.
pub(crate) const TOLERANCE_PX: f64 = 0.75;

/// The number of curved segments of `path`.
pub(crate) fn curve_count(path: &BezPath) -> usize {
    path.elements()
        .iter()
        .filter(|e| matches!(e, PathEl::CurveTo(..) | PathEl::QuadTo(..)))
        .count()
}

/// Whether `path` is long enough to be simplified.
pub(crate) fn is_long(path: &BezPath) -> bool {
    curve_count(path) >= LONG_CURVES
}

/// `path` (in page units) as straight pieces within [`TOLERANCE_PX`] of
/// its curves once `screen` maps it on screen, when it is long; `None`
/// when it is short or `screen` gives no size. Every node, subpath start
/// and closing stays as it is, so joins, bends and the places a path
/// leaves the window draw the same as in the full picture.
pub(crate) fn simplified(path: &BezPath, screen: Affine) -> Option<BezPath> {
    if !is_long(path) {
        return None;
    }
    let [a, b, c, d, _, _] = screen.as_coeffs();
    let scale = (a * d - b * c).abs().sqrt();
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let mut out = BezPath::new();
    tracedraw_core::geometry::flatten(path, TOLERANCE_PX / scale, &mut |el| out.push(el));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracedraw_core::geometry::{Point, Shape as _};

    /// A wavy open curve of `n` cubic segments across 100 mm.
    fn wave(n: usize) -> BezPath {
        let mut p = BezPath::new();
        p.move_to((0.0, 0.0));
        let step = 100.0 / n as f64;
        for i in 0..n {
            let x = i as f64 * step;
            let up = if i % 2 == 0 { 8.0 } else { -8.0 };
            p.curve_to((x + step / 3.0, up), (x + 2.0 * step / 3.0, up), (x + step, 0.0));
        }
        p
    }

    #[test]
    fn short_curves_stay_as_they_are() {
        assert!(simplified(&wave(LONG_CURVES - 1), Affine::scale(4.0)).is_none());
        assert!(simplified(&wave(LONG_CURVES), Affine::scale(4.0)).is_some());
    }

    #[test]
    fn a_long_curve_keeps_its_nodes_and_stays_within_the_tolerance() {
        let path = wave(64);
        let screen = Affine::scale(4.0);
        let quick = simplified(&path, screen).expect("long");
        assert!(quick.elements().iter().all(|e| matches!(e, PathEl::MoveTo(_) | PathEl::LineTo(_))));
        // Every node of the curve is a point of the simplified one.
        let points: Vec<Point> = quick.elements().iter().filter_map(|e| e.end_point()).collect();
        for el in path.elements() {
            let n = el.end_point().expect("node");
            assert!(points.iter().any(|q| (*q - n).hypot() < 1e-9), "{n:?} lost");
        }
        // The pieces stay within the tolerance of the curve, on screen.
        let full = screen * path.clone();
        for q in &points {
            let s = screen * *q;
            let near = full.segments().map(|seg| {
                use tracedraw_core::geometry::ParamCurveNearest;
                seg.nearest(s, 1e-6).distance_sq.sqrt()
            });
            assert!(near.fold(f64::MAX, f64::min) <= TOLERANCE_PX + 1e-6);
        }
        // The same box, give or take the tolerance.
        let (a, b) = (full.bounding_box(), (screen * quick.clone()).bounding_box());
        assert!((a.x0 - b.x0).abs() < 1.0 && (a.y0 - b.y0).abs() <= TOLERANCE_PX + 1e-6);
    }

    #[test]
    fn the_option_is_off_at_first() {
        assert!(!quick_curves());
        assert!(with_quick_curves_here(quick_curves));
        assert!(!quick_curves());
    }
}
