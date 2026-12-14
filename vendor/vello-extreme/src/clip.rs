//! Conservative clipping for a single open, solid, undashed stroke.
//! The caller inflates the world-space viewport for miters and antialiasing.
use crate::kurbo::{BezPath, PathEl, Point, Rect};

#[inline]
fn end(el: PathEl) -> Option<Point> {
    match el {
        PathEl::MoveTo(p) | PathEl::LineTo(p) | PathEl::QuadTo(_, p) | PathEl::CurveTo(_, _, p) => {
            Some(p)
        }
        PathEl::ClosePath => None,
    }
}

// A Bezier is contained by its control hull. Reject only when every
// control point is on the same outside side of a viewport plane.
#[inline]
fn outside(p: Point, e: PathEl, v: Rect) -> bool {
    let (a, b, c) = match e {
        PathEl::LineTo(a) => (a, a, a),
        PathEl::QuadTo(a, b) => (a, b, b),
        PathEl::CurveTo(a, b, c) => (a, b, c),
        _ => return false,
    };
    (p.x < v.x0 && a.x < v.x0 && b.x < v.x0 && c.x < v.x0)
        || (p.x > v.x1 && a.x > v.x1 && b.x > v.x1 && c.x > v.x1)
        || (p.y < v.y0 && a.y < v.y0 && b.y < v.y0 && c.y < v.y0)
        || (p.y > v.y1 && a.y > v.y1 && b.y > v.y1 && c.y > v.y1)
}

/// None keeps the source. A returned empty path means no visible stroke.
pub fn clip(path: &BezPath, view: Rect) -> Option<BezPath> {
    let (start, segments) = path.elements().split_first()?;
    let PathEl::MoveTo(origin) = *start else {
        return None;
    };
    if segments
        .iter()
        .any(|e| matches!(e, PathEl::MoveTo(_) | PathEl::ClosePath))
    {
        return None;
    }
    let before = |i: usize| {
        if i == 0 {
            Some(origin)
        } else {
            end(*segments.get(i - 1)?)
        }
    };
    let mut lo = 0;
    while lo < segments.len() && outside(before(lo)?, segments[lo], view) {
        lo += 1;
    }
    if lo == segments.len() {
        return Some(BezPath::new());
    }
    let mut hi = segments.len();
    while hi > lo + 1 && outside(before(hi - 1)?, segments[hi - 1], view) {
        hi -= 1;
    }
    // Preserve neighboring segments at joins. Never split an interior run
    // or alter control coordinates. Retain interior excursions outside view.
    lo = lo.saturating_sub(4);
    hi = hi.saturating_add(4).min(segments.len());
    if lo == 0 && hi == segments.len() {
        return None;
    }
    let mut out = Vec::with_capacity(hi - lo + 1);
    out.push(PathEl::MoveTo(before(lo)?));
    out.extend_from_slice(&segments[lo..hi]);
    Some(BezPath::from_vec(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trims_only_ends() {
        let mut p = BezPath::new();
        p.move_to((0., 0.));
        for x in 1..=40 {
            p.line_to((x as f64, 0.));
        }
        let q = clip(&p, Rect::new(16., -1., 24., 1.)).unwrap();
        assert_eq!(q.elements()[0], PathEl::MoveTo((11., 0.).into()));
        assert_eq!(&q.elements()[1..], &p.elements()[12..=29]);
        assert!(
            clip(&p, Rect::new(0., 2., 24., 4.))
                .unwrap()
                .elements()
                .is_empty()
        );
        p.close_path();
        assert!(clip(&p, Rect::new(16., -1., 24., 1.)).is_none());
    }
    #[test]
    fn crossing_control_hull_is_retained() {
        let mut p = BezPath::new();
        p.move_to((0., 0.));
        p.curve_to((30., 1.), (30., 2.), (0., 3.));
        assert!(clip(&p, Rect::new(16., -1., 24., 4.)).is_none());
    }
}
