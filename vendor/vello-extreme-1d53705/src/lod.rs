use crate::kurbo::{BezPath, PathEl, Point};

const LEVELS: [f64; 3] = [0.5, 1., 2.];
const EPS_PX: f64 = 1. / 64.;

pub struct Lod {
    original: BezPath,
    levels: [BezPath; LEVELS.len()],
}

impl Lod {
    pub fn new(path: &BezPath) -> Self {
        Self::construct(path, false)
    }

    /// Compact adjacent chords of a single open, solid road centerline.
    /// Each replacement is checked against the original controls at the
    /// same 1/64 pixel tolerance as `new`. Paint and joins are not bounded.
    pub fn roads(path: &BezPath) -> Self {
        Self::construct(path, true)
    }

    fn construct(path: &BezPath, roads: bool) -> Self {
        let mut lod = Self {
            original: path.clone(),
            levels: std::array::from_fn(|_| BezPath::new()),
        };
        let Some((&PathEl::MoveTo(start), rest)) = path.elements().split_first() else {
            return lod;
        };
        // Only a single open centerline is eligible. Never collapse a closed ring.
        if rest.is_empty()
            || rest
                .iter()
                .any(|el| matches!(el, PathEl::MoveTo(_) | PathEl::ClosePath))
        {
            return lod;
        }
        for p in &mut lod.levels {
            p.move_to(start);
        }
        if roads {
            let mut runs: [Vec<(usize, PathEl)>; LEVELS.len()] =
                std::array::from_fn(|_| Vec::new());
            build(start, rest, 0, &mut |i, el, count| {
                runs[i].push((count, el))
            });
            for ((out, runs), limit) in lod.levels.iter_mut().zip(runs).zip(LEVELS) {
                compact(start, rest, &runs, out, EPS_PX / limit);
            }
        } else {
            build(start, rest, 0, &mut |i, el, _| lod.levels[i].push(el));
        }
        lod
    }
    pub fn path(&self, z: f64) -> &BezPath {
        for (&limit, path) in LEVELS.iter().zip(&self.levels) {
            if z.abs() <= limit && !path.elements().is_empty() {
                return path;
            }
        }
        &self.original
    }
}

// Balanced subdivision can split an almost straight road at an arbitrary
// midpoint. Join up to four adjacent line runs across those boundaries.
// Each source element participates in a bounded number of checks. Retain
// every curve that could not be flattened by the original hierarchy.
fn compact(
    mut a: Point,
    mut source: &[PathEl],
    mut runs: &[(usize, PathEl)],
    out: &mut BezPath,
    eps: f64,
) {
    while let Some(&(mut count, mut next)) = runs.first() {
        let mut used = 1;
        if matches!(next, PathEl::LineTo(_)) {
            for &(extra, candidate) in runs.iter().skip(1).take(3) {
                let PathEl::LineTo(b) = candidate else { break };
                let d2 = error2(a, b, &source[..count + extra], eps);
                if !d2.is_finite() || d2 > eps * eps {
                    break;
                }
                next = candidate;
                count += extra;
                used += 1;
            }
        }
        out.push(next);
        a = end(next);
        source = &source[count..];
        runs = &runs[used..];
    }
}

fn end(e: PathEl) -> Point {
    match e {
        PathEl::LineTo(p) | PathEl::QuadTo(_, p) | PathEl::CurveTo(_, _, p) | PathEl::MoveTo(p) => {
            p
        }
        PathEl::ClosePath => unreachable!(),
    }
}

// Convex hull containment bounds the whole curve, including between nodes.
// Reject folds so a reversal cannot lose its join. Stop on the first violation.
pub(crate) fn error2(a: Point, b: Point, els: &[PathEl], eps: f64) -> f64 {
    let v = b - a;
    let vv = v.hypot2();
    if vv <= 0. {
        return f64::INFINITY;
    }
    let bound = eps * eps * vv;
    let mut worst: f64 = 0.;
    let mut last = 0.;
    let mut accept = |p: Point| {
        let u = p - a;
        let dot = u.dot(v);
        if dot < last || dot > vv {
            return false;
        }
        last = dot;
        let cross = u.cross(v);
        worst = worst.max(cross * cross);
        worst <= bound
    };
    for &e in els {
        let ok = match e {
            PathEl::LineTo(p) => accept(p),
            PathEl::QuadTo(q, p) => accept(q) && accept(p),
            PathEl::CurveTo(q, r, p) => accept(q) && accept(r) && accept(p),
            _ => false,
        };
        if !ok {
            return f64::INFINITY;
        }
    }
    worst / vv
}

// A level stops descending as soon as the complete source interval fits.
// Each child is compared with the original controls, never a coarser level.
fn build(a: Point, els: &[PathEl], mut i: usize, emit: &mut impl FnMut(usize, PathEl, usize)) {
    let b = end(els[els.len() - 1]);
    let d2 = error2(a, b, els, EPS_PX / LEVELS[i]);
    while i < LEVELS.len() && d2 <= (EPS_PX / LEVELS[i]).powi(2) {
        emit(i, PathEl::LineTo(b), els.len());
        i += 1;
    }
    if i == LEVELS.len() {
        return;
    }
    if els.len() == 1 {
        for level in i..LEVELS.len() {
            emit(level, els[0], 1);
        }
        return;
    }
    let (l, r) = els.split_at(els.len() / 2);
    build(a, l, i, emit);
    build(end(l[l.len() - 1]), r, i, emit);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roads_merge_across_midpoints_without_losing_the_corner() {
        let mut path = BezPath::new();
        path.move_to((0., 0.));
        for x in 0..3 {
            let x = f64::from(x);
            path.curve_to((x + 0.3, 0.), (x + 0.7, 0.), (x + 1., 0.));
        }
        path.line_to((3., 1.));
        let roads = Lod::roads(&path);
        let baseline = Lod::new(&path);
        for z in LEVELS {
            assert_eq!(baseline.path(z).elements().len(), 4);
            assert_eq!(
                roads.path(z).elements(),
                &[
                    PathEl::MoveTo(Point::new(0., 0.)),
                    PathEl::LineTo(Point::new(3., 0.)),
                    PathEl::LineTo(Point::new(3., 1.)),
                ]
            );
        }
        assert_eq!(roads.path(2.1), &path);
        path.close_path();
        assert_eq!(Lod::roads(&path).path(1.), &path);
    }

    #[test]
    fn road_merges_check_original_controls_and_folds() {
        let mut path = BezPath::new();
        path.move_to((0., 0.));
        // The shared endpoint fits the chord, but the second control does not.
        path.curve_to((0.3, 0.004), (0.7, 0.010), (1., 0.006));
        path.line_to((2., 0.));
        assert_eq!(Lod::roads(&path).path(2.), Lod::new(&path).path(2.));
        let mut fold = BezPath::new();
        fold.move_to((0., 0.));
        fold.line_to((2., 0.));
        fold.line_to((1., 0.));
        assert_eq!(Lod::roads(&fold).path(1.), &fold);
    }

    #[test]
    fn hierarchy() {
        let mut path = BezPath::new();
        path.move_to((0., 0.));
        path.line_to((1., 0.02));
        path.line_to((2., 0.));
        let lod = Lod::new(&path);
        assert_eq!(lod.path(0.5).elements().len(), 2);
        assert_eq!(lod.path(1.), &path);
        assert_eq!(lod.path(3.), &path);
        path.close_path();
        assert_eq!(Lod::new(&path).path(0.5), &path);
    }
    #[test]
    fn folds_and_curves() {
        let mut path = BezPath::new();
        path.move_to((0., 0.));
        path.curve_to((1., 0.), (-1., 0.), (2., 0.));
        path.curve_to((3., 1.), (4., 0.), (5., 0.));
        assert_eq!(Lod::new(&path).path(0.5), &path);
    }
}
