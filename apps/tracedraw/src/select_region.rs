//! Which objects a marquee (Pick tool) or a lasso (Freehand Pick) takes:
//! those lying wholly inside it, or with Alt every object it touches. See
//! docs/behavior/pick-tool.md and docs/behavior/free-transform.md.

use tracedraw_core::geometry::{rect_path, BezPath, PathEl, Point, Rect, Shape as _};
use tracedraw_core::{Shape, ShapeKind};

/// Flattening tolerance for outlines, page millimetres.
const FLAT_MM: f64 = 0.05;

/// The region a selection drag drew.
#[derive(Debug, Clone, Copy)]
pub enum Region<'a> {
    Rect(Rect),
    /// A closed polygon (the lasso), even-odd.
    Polygon(&'a [Point]),
}

impl Region<'_> {
    fn contains(&self, p: Point) -> bool {
        match self {
            Region::Rect(r) => p.x >= r.x0 && p.x <= r.x1 && p.y >= r.y0 && p.y <= r.y1,
            Region::Polygon(pts) => point_in_polygon(pts, p),
        }
    }

    pub(crate) fn bounds(&self) -> Rect {
        match self {
            Region::Rect(r) => *r,
            Region::Polygon(pts) => pts
                .iter()
                .fold(None::<Rect>, |acc, p| {
                    let r = Rect::from_points(*p, *p);
                    Some(acc.map_or(r, |a| a.union(r)))
                })
                .unwrap_or(Rect::ZERO),
        }
    }

    /// The region's edges, closed.
    fn edges(&self) -> Vec<(Point, Point)> {
        let pts: Vec<Point> = match self {
            Region::Rect(r) => vec![
                Point::new(r.x0, r.y0),
                Point::new(r.x1, r.y0),
                Point::new(r.x1, r.y1),
                Point::new(r.x0, r.y1),
            ],
            Region::Polygon(pts) => pts.to_vec(),
        };
        let n = pts.len();
        (0..n).map(|i| (pts[i], pts[(i + 1) % n])).collect()
    }

    /// A point of the region, to tell whether the region lies in a fill.
    fn sample(&self) -> Option<Point> {
        match self {
            Region::Rect(r) => Some(r.center()),
            Region::Polygon(pts) => pts.first().copied(),
        }
    }
}

/// Even-odd point in polygon.
pub fn point_in_polygon(pts: &[Point], p: Point) -> bool {
    let n = pts.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let (a, b) = (pts[i], pts[j]);
        if (a.y > p.y) != (b.y > p.y) {
            let x = (b.x - a.x) * (p.y - a.y) / (b.y - a.y) + a.x;
            if p.x < x {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

/// The flattened subpaths of `path`, each closed one ending on its first
/// point.
fn polylines(path: &BezPath) -> Vec<Vec<Point>> {
    let mut out: Vec<Vec<Point>> = Vec::new();
    let mut cur: Vec<Point> = Vec::new();
    tracedraw_core::geometry::flatten(path, FLAT_MM, &mut |el| match el {
        PathEl::MoveTo(p) => {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            cur.push(p);
        }
        PathEl::LineTo(p) => cur.push(p),
        PathEl::ClosePath => {
            if let Some(first) = cur.first().copied() {
                cur.push(first);
            }
        }
        _ => {}
    });
    if !cur.is_empty() {
        out.push(cur);
    }
    out.retain(|l| l.iter().all(|p| p.x.is_finite() && p.y.is_finite()));
    out
}

/// The segments `a`-`b` and `c`-`d` meet (touching ends count).
fn segments_meet(a: Point, b: Point, c: Point, d: Point) -> bool {
    let cross =
        |o: Point, p: Point, q: Point| (p.x - o.x) * (q.y - o.y) - (p.y - o.y) * (q.x - o.x);
    let on = |o: Point, p: Point, q: Point| {
        q.x >= o.x.min(p.x) && q.x <= o.x.max(p.x) && q.y >= o.y.min(p.y) && q.y <= o.y.max(p.y)
    };
    let (d1, d2) = (cross(c, d, a), cross(c, d, b));
    let (d3, d4) = (cross(a, b, c), cross(a, b, d));
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
    {
        return true;
    }
    (d1 == 0.0 && on(c, d, a))
        || (d2 == 0.0 && on(c, d, b))
        || (d3 == 0.0 && on(a, b, c))
        || (d4 == 0.0 && on(a, b, d))
}

fn overlap(a: Rect, b: Rect) -> bool {
    a.x0 <= b.x1 && b.x0 <= a.x1 && a.y0 <= b.y1 && b.y0 <= a.y1
}

/// Kinds that count anywhere inside their box.
fn boxed(s: &Shape) -> bool {
    matches!(
        s.kind,
        ShapeKind::Text { .. }
            | ShapeKind::Table(_)
            | ShapeKind::Bitmap { .. }
            | ShapeKind::ClipFrame { .. }
            | ShapeKind::SymbolInstance { .. }
    )
}

/// The children of a group (`g` in page space), each in page space.
fn children_on_page(g: &Shape) -> Vec<Shape> {
    match &g.kind {
        ShapeKind::Group { children } => children
            .iter()
            .filter(|c| c.visible)
            .map(|c| {
                let mut c = c.clone();
                c.transform_by(g.transform);
                c
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// How a region takes an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Take {
    /// The object lies wholly inside the region, or the region crosses
    /// or holds part of its outline.
    Outline,
    /// The whole region lies inside the object, touching no part of its
    /// outline: in its fill, or in the box of a text, a bitmap and the
    /// like.
    Within,
}

/// The region takes `s` (in page space): wholly inside it, or with
/// `touching` when it crosses or holds part of the object's outline, or
/// lies in an object whose inside counts (`fill_counts`: filled, or
/// "Treat all objects as filled"; text, bitmaps and the like always).
pub fn takes(
    region: Region,
    s: &Shape,
    touching: bool,
    fill_counts: &dyn Fn(&Shape) -> bool,
) -> bool {
    takes_how(region, s, touching, fill_counts).is_some()
}

/// Preserve selection order, then append new hits in paint order. A shape
/// appears at most once even when multiple paths point at the same ID.
pub(crate) fn merge_hits(
    prior: &[tracedraw_core::ShapeId],
    hits: impl Iterator<Item = tracedraw_core::ShapeId> + Clone,
    toggle: bool,
) -> Vec<tracedraw_core::ShapeId> {
    let mut pending: std::collections::HashSet<_> = hits.clone().collect();
    let mut result: Vec<_> = prior.iter().copied()
        .filter(|id| !toggle || !pending.contains(id))
        .collect();
    for id in prior { pending.remove(id); }
    result.reserve(pending.len());
    result.extend(hits.filter(|id| pending.remove(id)));
    result
}

#[test]
fn region_hits_keep_order_and_toggle_only_once() {
    use tracedraw_core::ShapeId;
    let [a, b, c, d] = [1, 2, 3, 4].map(ShapeId);
    let hits = [d, b, c, d, b];
    assert_eq!(merge_hits(&[b, a], hits.into_iter(), true), vec![a, d, c]);
    assert_eq!(merge_hits(&[b, a], hits.into_iter(), false), vec![b, a, d, c]);
}

type MarqueeKey = (u64, u64, tracedraw_core::PageId, bool, bool, bool, Option<tracedraw_core::LayerId>);

/// Exact classifications for one completed marquee. Each layer grid separately
/// retains ordered candidate slots. During selection,
/// visibility, lock state, layer reach and paint order are read afresh.
#[derive(Default)]
pub(crate) struct MarqueeCache {
    last: Option<(MarqueeKey, Rect)>,
    hits: std::collections::HashMap<tracedraw_core::ShapeId, Option<Take>>,
}

impl MarqueeCache {
    pub(crate) fn query(
        &mut self,
        key: MarqueeKey,
        area: Rect,
        shapes: &[&Shape],
        fill_counts: &dyn Fn(&Shape) -> bool,
        mut changed: impl FnMut(Rect, &mut dyn FnMut(tracedraw_core::ShapeId)),
    ) -> Vec<usize> {
        // Limit retained storage only. A larger selection always runs in full.
        const CAP: usize = 8 * 1024 * 1024 / 32;
        if shapes.len() > CAP || !area.is_finite() || area.width() <= 0. || area.height() <= 0. {
            *self = Self::default();
            return taken(Region::Rect(area), shapes, key.3, fill_counts);
        }
        let old = self.last.replace((key, area));
        if let Some((_, prev)) = old.filter(|(k, r)| {
            let common = r.intersect(area);
            *k == key && common.area() > 0.6 * r.area().max(area.area())
        }) {
            // Include both boundaries so an object touching an edge is retested.
            // Candidates outside the grid prefix are conservatively invalidated.
            let span = prev.union(area);
            // The vertical strips already cover the corners. Restrict the
            // horizontal queries to the shared width, including both edges.
            let common = prev.intersect(area);
            let mut forget = |id| { self.hits.remove(&id); };
            for (x, y) in [(prev.x0, area.x0), (prev.x1, area.x1)] {
                if x != y {
                    changed(Rect::new(x.min(y), span.y0, x.max(y), span.y1), &mut forget);
                }
            }
            for (x, y) in [(prev.y0, area.y0), (prev.y1, area.y1)] {
                if x != y {
                    changed(Rect::new(common.x0, x.min(y), common.x1, x.max(y)), &mut forget);
                }
            }
        } else {
            self.hits.clear();
        }
        let mut how = Vec::with_capacity(shapes.len());
        for s in shapes {
            if self.hits.len() >= CAP && !self.hits.contains_key(&s.id) {
                self.hits.clear();
            }
            how.push(*self.hits.entry(s.id).or_insert_with(|| {
                takes_how(Region::Rect(area), s, key.3, fill_counts)
            }));
        }
        selected_indices(&how)
    }
}

/// The objects of `shapes` (in page space) a selection drag over
/// `region` takes, by their place in `shapes`. A touching drag that
/// crosses or holds the outline of some object leaves out the objects
/// it merely lies in (#1503): a frame drawn round a small object over,
/// or hidden behind, a larger filled one takes the small object alone.
/// A drag that touches no outline at all takes the objects it lies in,
/// as before.
pub fn taken<S: std::borrow::Borrow<Shape>>(
    region: Region,
    shapes: &[S],
    touching: bool,
    fill_counts: &dyn Fn(&Shape) -> bool,
) -> Vec<usize> {
    let how: Vec<Option<Take>> = shapes
        .iter()
        .map(|s| takes_how(region, s.borrow(), touching, fill_counts))
        .collect();
    selected_indices(&how)
}

fn selected_indices(how: &[Option<Take>]) -> Vec<usize> {
    let by_outline = how.contains(&Some(Take::Outline));
    how.iter()
        .enumerate()
        .filter(|(_, h)| match h {
            Some(Take::Outline) => true,
            Some(Take::Within) => !by_outline,
            None => false,
        })
        .map(|(i, _)| i)
        .collect()
}

/// [`takes`], with how: by the object's outline, or only by lying
/// inside it.
pub fn takes_how(
    region: Region,
    s: &Shape,
    touching: bool,
    fill_counts: &dyn Fn(&Shape) -> bool,
) -> Option<Take> {
    // Of several parts touched, one touched by its outline counts.
    let any = |parts: &[Shape]| -> Option<Take> {
        let mut found = None;
        for q in parts {
            match takes_how(region, q, true, fill_counts) {
                Some(Take::Outline) => return Some(Take::Outline),
                Some(Take::Within) => found = Some(Take::Within),
                None => {}
            }
        }
        found
    };
    let whole = |yes: bool| yes.then_some(Take::Outline);
    if !s.effects.is_empty() {
        // What the object draws: its warped outline and the objects its
        // effects add; wholly inside means all of them.
        let ev = tracedraw_core::live::evaluate(s);
        let parts: Vec<Shape> = std::iter::once(ev.main)
            .chain(ev.below)
            .chain(ev.above)
            // An object a bevelled extrusion draws among its faces is an
            // empty path at the origin (#3227).
            .filter(|part| !part.is_empty_path())
            .map(|mut part| {
                part.effects.clear();
                part
            })
            .collect();
        return if touching {
            any(&parts)
        } else {
            whole(parts.iter().all(|q| takes(region, q, false, fill_counts)))
        };
    }
    let b = s.bounds();
    if !b.x0.is_finite() || !b.y0.is_finite() || !b.x1.is_finite() || !b.y1.is_finite() {
        return None;
    }
    if !touching {
        // A group lies inside when each of its shown objects does, by
        // either marquee: the rectangle tested the group's whole box,
        // hidden objects and all (#4136).
        if matches!(s.kind, ShapeKind::Group { .. }) {
            let kids = children_on_page(s);
            return whole(
                !kids.is_empty() && kids.iter().all(|c| takes(region, c, false, fill_counts)),
            );
        }
        return whole(match region {
            Region::Rect(r) => r.contains_rect(b),
            Region::Polygon(_) => {
                let outline = if boxed(s) {
                    rect_path(b, 0.0)
                } else {
                    s.page_path()
                };
                let lines = polylines(&outline);
                !lines.is_empty() && lines.iter().flatten().all(|p| region.contains(*p))
            }
        });
    }
    if !overlap(region.bounds(), b) {
        return None;
    }
    if matches!(s.kind, ShapeKind::Group { .. }) {
        return any(&children_on_page(s));
    }
    let (outline, inside) = if boxed(s) {
        (rect_path(b, 0.0), true)
    } else {
        (s.page_path(), fill_counts(s))
    };
    let lines = polylines(&outline);
    if lines.iter().flatten().any(|p| region.contains(*p)) {
        return Some(Take::Outline);
    }
    let edges = region.edges();
    for line in &lines {
        for seg in line.windows(2) {
            if edges
                .iter()
                .any(|(c, d)| segments_meet(seg[0], seg[1], *c, *d))
            {
                return Some(Take::Outline);
            }
        }
    }
    // The whole region lies inside the object; an open curve's inside is
    // that of the curve closed across its open ends, as its fill shows
    // (the raw path took one half of a slanted line's box, #4032). The
    // raw path stays the outline crossed above: the closing chord is no
    // drawn edge.
    let inside_path = if s.kind.is_open_curve() {
        tracedraw_core::command::close_subpaths(&outline)
    } else {
        outline
    };
    (inside && region.sample().is_some_and(|p| inside_path.contains(p))).then_some(Take::Within)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracedraw_core::{Color, Fill, ShapeId};

    fn rect_shape(id: u64, r: Rect, filled: bool) -> Shape {
        let mut s = Shape::new(
            ShapeId(id),
            ShapeKind::Rect {
                rect: r,
                radius: 0.0,
                corners: None,
            },
        );
        if filled {
            s.fill = Fill::Solid(Color::rgb8(255, 0, 0));
        }
        s
    }

    #[test]
    fn diagonal_marquee_does_not_query_the_same_corners_twice() {
        let mut cache = MarqueeCache::default();
        let key = (1, 1, tracedraw_core::PageId(1), false, false, true, None);
        let old = Rect::new(0., 0., 100., 100.);
        let new = Rect::new(5., 10., 105., 110.);
        let mut strips = Vec::new();
        for area in [old, new, new] {
            cache.query(key, area, &[], &filled, |strip, _| strips.push(strip));
        }
        assert_eq!(strips.len(), 4);
        assert_eq!(strips.iter().map(|r| r.area()).sum::<f64>(), 2900.);
    }

    #[test]
    fn repeated_marquee_retests_changed_strips_and_reapplies_outline_priority() {
        let background = rect_shape(1, Rect::new(-50., -50., 200., 200.), true);
        let edge = rect_shape(2, Rect::new(96., 20., 101., 25.), true);
        let shapes = [&background, &edge];
        let mut cache = MarqueeCache::default();
        let mut key = (1, 1, tracedraw_core::PageId(1), true, false, true, None);
        for (rev, right, expected) in [(1, 95., 0), (1, 103., 1), (1, 95., 0), (2, 95., 0)] {
            key.1 = rev;
            let area = Rect::new(0., 0., right, 100.);
            let hits = cache.query(key, area, &shapes, &filled, |strip, forget| {
                assert_eq!(strip, Rect::new(95., 0., 103., 100.));
                for s in shapes {
                    if overlap(strip, s.bounds()) {
                        forget(s.id);
                    }
                }
            });
            assert_eq!(hits, [expected]);
            assert_eq!(hits, taken(Region::Rect(area), &shapes, true, &filled));
        }
    }

    fn filled(s: &Shape) -> bool {
        !matches!(s.fill, Fill::None)
    }

    #[test]
    fn a_marquee_takes_what_is_inside_or_with_alt_what_it_touches() {
        let s = rect_shape(1, Rect::new(10.0, 10.0, 30.0, 30.0), false);
        let around = Region::Rect(Rect::new(0.0, 0.0, 40.0, 40.0));
        let across = Region::Rect(Rect::new(20.0, 0.0, 40.0, 20.0));
        let inside = Region::Rect(Rect::new(15.0, 15.0, 25.0, 25.0));
        let apart = Region::Rect(Rect::new(50.0, 50.0, 60.0, 60.0));
        assert!(takes(around, &s, false, &filled));
        assert!(!takes(across, &s, false, &filled));
        assert!(takes(across, &s, true, &filled));
        assert!(!takes(apart, &s, true, &filled));
        // Inside an outline-only rectangle nothing is touched; inside a
        // filled one the fill is.
        assert!(!takes(inside, &s, true, &filled));
        let f = rect_shape(2, Rect::new(10.0, 10.0, 30.0, 30.0), true);
        assert!(takes(inside, &f, true, &filled));
    }

    /// A slanted open line is taken by a touching marquee that crosses
    /// it, not by one lying in the empty half of its box (#4032); an
    /// open zigzag is not taken by a marquee crossing only the chord that
    /// would close it.
    #[test]
    fn an_open_line_is_not_inside_the_empty_half_of_its_box() {
        let mut path = tracedraw_core::geometry::BezPath::new();
        path.move_to((0.0, 0.0));
        path.line_to((100.0, 100.0));
        let line = Shape::new(ShapeId(1), ShapeKind::Path { path, closed: false });
        let all = |_: &Shape| true;
        for empty in [
            Rect::new(70.0, 10.0, 80.0, 20.0),
            Rect::new(10.0, 70.0, 20.0, 80.0),
        ] {
            assert_eq!(takes_how(Region::Rect(empty), &line, true, &all), None, "{empty:?}");
        }
        let across = Region::Rect(Rect::new(40.0, 45.0, 60.0, 55.0));
        assert_eq!(takes_how(across, &line, true, &all), Some(Take::Outline));
        // A V open at the top: the chord across the top is not an edge.
        let mut v = tracedraw_core::geometry::BezPath::new();
        v.move_to((0.0, 0.0));
        v.line_to((50.0, 100.0));
        v.line_to((100.0, 0.0));
        let v = Shape::new(ShapeId(2), ShapeKind::Path { path: v, closed: false });
        let on_chord = Region::Rect(Rect::new(40.0, -6.0, 60.0, 4.0));
        assert_eq!(takes_how(on_chord, &v, true, &all), None);
        // Inside the V (its fill as shown) it is taken as lying within.
        let within = Region::Rect(Rect::new(45.0, 20.0, 55.0, 30.0));
        assert_eq!(takes_how(within, &v, true, &all), Some(Take::Within));
    }

    /// A touching frame or lasso drawn round a small object that lies
    /// over, or hidden behind, a larger filled one takes the small
    /// object alone; drawn inside the large one and touching no outline,
    /// it takes the large one as before (#1503).
    #[test]
    fn a_touching_drag_leaves_out_the_object_it_merely_lies_in() {
        let large = rect_shape(1, Rect::new(0.0, 0.0, 100.0, 100.0), true);
        let small = rect_shape(2, Rect::new(40.0, 40.0, 50.0, 50.0), true);
        let far = rect_shape(3, Rect::new(200.0, 0.0, 210.0, 10.0), true);
        let round_small = Region::Rect(Rect::new(35.0, 35.0, 55.0, 55.0));
        assert_eq!(
            takes_how(round_small, &large, true, &filled),
            Some(Take::Within)
        );
        assert_eq!(
            takes_how(round_small, &small, true, &filled),
            Some(Take::Outline)
        );
        // The small one in front of the large one, or behind it.
        for shapes in [
            vec![large.clone(), small.clone(), far.clone()],
            vec![small.clone(), large.clone(), far.clone()],
        ] {
            let got: Vec<u64> = taken(round_small, &shapes, true, &filled)
                .into_iter()
                .map(|i| shapes[i].id.0)
                .collect();
            assert_eq!(got, vec![2]);
        }
        let shapes = vec![large.clone(), small.clone(), far];
        // Across the small one's edge only: still the small one alone.
        let across = Region::Rect(Rect::new(45.0, 45.0, 60.0, 60.0));
        assert_eq!(taken(across, &shapes, true, &filled), vec![1]);
        // A lasso round the small one.
        let lasso = [
            Point::new(45.0, 30.0),
            Point::new(60.0, 45.0),
            Point::new(45.0, 60.0),
            Point::new(30.0, 45.0),
        ];
        assert_eq!(
            taken(Region::Polygon(&lasso), &shapes, true, &filled),
            vec![1]
        );
        // In the large one's fill, touching no outline: the large one.
        let in_fill = Region::Rect(Rect::new(10.0, 10.0, 20.0, 20.0));
        assert_eq!(taken(in_fill, &shapes, true, &filled), vec![0]);
        // Across the large one's edge too: both.
        let both = Region::Rect(Rect::new(-5.0, 35.0, 55.0, 55.0));
        assert_eq!(taken(both, &shapes, true, &filled), vec![0, 1]);
        // Not touching: wholly inside only, as ever.
        assert_eq!(taken(round_small, &shapes, false, &filled), vec![1]);
    }

    #[test]
    fn a_lasso_takes_objects_wholly_inside_or_touched() {
        let s = rect_shape(1, Rect::new(10.0, 10.0, 20.0, 20.0), false);
        // A diamond around the square.
        let diamond = [
            Point::new(15.0, -5.0),
            Point::new(35.0, 15.0),
            Point::new(15.0, 35.0),
            Point::new(-5.0, 15.0),
        ];
        assert!(takes(Region::Polygon(&diamond), &s, false, &filled));
        // A triangle over its right half.
        let half = [
            Point::new(15.0, 0.0),
            Point::new(40.0, 0.0),
            Point::new(40.0, 30.0),
            Point::new(15.0, 30.0),
        ];
        assert!(!takes(Region::Polygon(&half), &s, false, &filled));
        assert!(takes(Region::Polygon(&half), &s, true, &filled));
        // Degenerate lassos take nothing.
        assert!(!takes(Region::Polygon(&diamond[..2]), &s, false, &filled));
    }

    #[test]
    fn groups_count_by_their_objects() {
        let a = rect_shape(1, Rect::new(0.0, 0.0, 10.0, 10.0), false);
        let b = rect_shape(2, Rect::new(30.0, 0.0, 40.0, 10.0), false);
        let g = Shape::new(
            ShapeId(3),
            ShapeKind::Group {
                children: vec![a, b],
            },
        );
        // Between the two rectangles: inside the group's box, touching
        // neither.
        let gap = Region::Rect(Rect::new(15.0, 2.0, 25.0, 8.0));
        assert!(!takes(gap, &g, true, &filled));
        let over_b = Region::Rect(Rect::new(35.0, -5.0, 50.0, 5.0));
        assert!(takes(over_b, &g, true, &filled));
        assert!(!takes(over_b, &g, false, &filled));
    }

    /// A group of open lines is wholly inside a rectangle marquee when
    /// each of its shown lines is, as with the lasso; a hidden member
    /// far away no longer keeps it out (#4136).
    #[test]
    fn a_marquee_takes_a_group_of_lines_by_its_shown_lines() {
        let line = |id: u64, a: (f64, f64), b: (f64, f64)| {
            let mut path = tracedraw_core::geometry::BezPath::new();
            path.move_to(a);
            path.line_to(b);
            Shape::new(ShapeId(id), ShapeKind::Path { path, closed: false })
        };
        let mut hidden = line(3, (200.0, 200.0), (250.0, 260.0));
        hidden.visible = false;
        let g = Shape::new(
            ShapeId(4),
            ShapeKind::Group {
                children: vec![
                    line(1, (0.0, 0.0), (10.0, 20.0)),
                    line(2, (90.0, 80.0), (100.0, 100.0)),
                    hidden,
                ],
            },
        );
        let around = Rect::new(-5.0, -5.0, 105.0, 105.0);
        assert!(takes(Region::Rect(around), &g, false, &filled));
        let poly = [
            Point::new(around.x0, around.y0),
            Point::new(around.x1, around.y0),
            Point::new(around.x1, around.y1),
            Point::new(around.x0, around.y1),
        ];
        assert!(takes(Region::Polygon(&poly), &g, false, &filled));
        // Round one line only: the group is not wholly inside.
        let one = Region::Rect(Rect::new(-5.0, -5.0, 20.0, 25.0));
        assert!(!takes(one, &g, false, &filled));
    }

    #[test]
    fn crossing_segments_meet() {
        let p = Point::new;
        assert!(segments_meet(
            p(0.0, 0.0),
            p(10.0, 10.0),
            p(0.0, 10.0),
            p(10.0, 0.0)
        ));
        assert!(!segments_meet(
            p(0.0, 0.0),
            p(1.0, 1.0),
            p(5.0, 0.0),
            p(6.0, 1.0)
        ));
        // Touching ends.
        assert!(segments_meet(
            p(0.0, 0.0),
            p(5.0, 0.0),
            p(5.0, 0.0),
            p(5.0, 5.0)
        ));
    }
}
