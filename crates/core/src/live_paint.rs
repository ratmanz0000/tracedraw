//! Live paint (the Smart Fill tool with Live ticked): the areas the lines
//! of a group close off, filled where the user clicked and kept live.
//! Each fill is a point in the group's own space with its colour; the
//! group draws, under its objects, the area its outlines close around each
//! point as they are now, so moving a line moves the edge of every fill
//! it bounds. A point that ends up outside every closed area (the lines
//! opened up) draws nothing until the lines close round it again. Drawn
//! by the live effect [`crate::live::Effect::LivePaint`].

use crate::document::{Shape, ShapeKind};
use crate::geometry::{Affine, BezPath, Point};
use crate::shaping::{enclosed_visible_area, Enclosed};
use crate::style::{Fill, Stroke};
use crate::Color;

/// The most fills one group keeps.
pub const MAX_FILLS: usize = 500;

/// The outlines of the objects in `children` (in the group's space),
/// inside groups too, each as a wall only (fills hide nothing). With
/// `edges`, each outline's band too, as an opaque object over its middle
/// line, so the areas stop at the band's inner edge (#4298); the bands
/// are kept in `bands`.
fn walls(
    children: &[Shape],
    parent: Affine,
    edges: bool,
    out: &mut Vec<(BezPath, bool)>,
    bands: &mut Vec<BezPath>,
) {
    for c in children {
        let t = parent * c.transform;
        match &c.kind {
            ShapeKind::Group { children } => walls(children, t, edges, out, bands),
            ShapeKind::Bitmap { .. } => {}
            _ => {
                let path = t * c.local_path();
                let band = c
                    .stroke
                    .as_ref()
                    .filter(|st| edges && st.width > crate::style::Stroke::HAIRLINE + 1e-9)
                    .map(|st| crate::shaping::stroke_area(&path, st))
                    .filter(|b| !b.elements().is_empty());
                out.push((path, false));
                if let Some(b) = band {
                    out.push((b.clone(), true));
                    bands.push(b);
                }
            }
        }
    }
}

/// The area the walls close round `p`, none when `p` lies on a band.
fn area_in(parts: &[(BezPath, bool)], bands: &[BezPath], p: Point) -> Option<BezPath> {
    if bands.iter().any(|b| kurbo::Shape::winding(b, p) != 0) {
        return None;
    }
    match enclosed_visible_area(parts, p) {
        Enclosed::Area(a) if !a.elements().is_empty() => Some(a),
        _ => None,
    }
}

/// The walls of a group's lines with whether each hides what lies
/// beneath it, and the bands of its outlines.
type Walls = (Vec<(BezPath, bool)>, Vec<BezPath>);

fn walls_of(group: &Shape, edges: bool) -> Option<Walls> {
    let ShapeKind::Group { children } = &group.kind else {
        return None;
    };
    let (mut parts, mut bands) = (Vec::new(), Vec::new());
    walls(children, Affine::IDENTITY, edges, &mut parts, &mut bands);
    Some((parts, bands))
}

/// The area the lines of `group` close around `p` (both in the group's
/// own space), if they close one.
pub fn region_at(group: &Shape, p: Point) -> Option<BezPath> {
    region_at_with(group, p, false)
}

/// [`region_at`], with `edges`: the lines count as wide as they are
/// drawn (#4298).
pub fn region_at_with(group: &Shape, p: Point, edges: bool) -> Option<BezPath> {
    let (parts, bands) = walls_of(group, edges)?;
    area_in(&parts, &bands, p)
}

/// The filled areas the effect draws under `group`'s objects: one for
/// each fill whose point the lines close round, in the fills' order.
pub fn paint_shapes(group: &Shape, fills: &[(f64, f64, Color)]) -> Vec<Shape> {
    paint_shapes_with(group, fills, None, false)
}

/// [`paint_shapes`], each area drawn with `outline`, and with `edges`
/// stopping at the inner edges of the lines (#4298).
pub fn paint_shapes_with(
    group: &Shape,
    fills: &[(f64, f64, Color)],
    outline: Option<&Stroke>,
    edges: bool,
) -> Vec<Shape> {
    let Some((parts, bands)) = walls_of(group, edges) else {
        return Vec::new();
    };
    fills
        .iter()
        .take(MAX_FILLS)
        .filter_map(|&(x, y, color)| {
            let path = area_in(&parts, &bands, Point::new(x, y))?;
            let mut s = Shape::new(group.id, ShapeKind::Path { path, closed: true });
            s.transform = group.transform;
            s.fill = Fill::Solid(color);
            s.stroke = outline.cloned();
            s.name = Some("Live Paint".into());
            Some(s)
        })
        .collect()
}

/// `fills` with a click at `p` (group space) in `color`: the fill whose
/// area holds `p` takes the colour (or goes, with `None`), otherwise a
/// new fill is added there. Whether anything changed: a click outside
/// every closed area changes nothing.
pub fn paint_at(
    group: &Shape,
    fills: &mut Vec<(f64, f64, Color)>,
    p: Point,
    color: Option<Color>,
) -> bool {
    paint_at_with(group, fills, p, color, false)
}

/// [`paint_at`] with the lines counted as wide as drawn (`edges`).
pub fn paint_at_with(
    group: &Shape,
    fills: &mut Vec<(f64, f64, Color)>,
    p: Point,
    color: Option<Color>,
    edges: bool,
) -> bool {
    let Some((parts, bands)) = walls_of(group, edges) else {
        return false;
    };
    let Some(area) = area_in(&parts, &bands, p) else {
        return false;
    };
    let same = |&(x, y, _): &(f64, f64, Color)| {
        area_in(&parts, &bands, Point::new(x, y)).is_some_and(|a| a == area)
    };
    let had = fills.len();
    fills.retain(|f| !same(f));
    match color {
        Some(c) if fills.len() < MAX_FILLS => {
            fills.push((p.x, p.y, c));
            true
        }
        _ => fills.len() != had,
    }
}

/// The index in `fills` of the fill whose area holds `p` (group space),
/// as the effect draws it: the last such, drawn on top (#4300).
pub fn fill_at(group: &Shape, fills: &[(f64, f64, Color)], p: Point, edges: bool) -> Option<usize> {
    let (parts, bands) = walls_of(group, edges)?;
    let area = area_in(&parts, &bands, p)?;
    fills
        .iter()
        .take(MAX_FILLS)
        .rposition(|&(x, y, _)| area_in(&parts, &bands, Point::new(x, y)).is_some_and(|a| a == area))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(a: (f64, f64), b: (f64, f64)) -> Shape {
        let mut p = BezPath::new();
        p.move_to(a);
        p.line_to(b);
        Shape::new(
            crate::ShapeId(1),
            ShapeKind::Path {
                path: p,
                closed: false,
            },
        )
    }

    /// A noughts-and-crosses grid of four lines in a square: a click in
    /// a cell fills that cell; the fill follows a line that moves; a
    /// second click in the same cell recolours it, None takes it away,
    /// and a click outside the square changes nothing.
    #[test]
    fn live_paint_fills_follow_the_lines() {
        let grid = |x1: f64| {
            let kids = vec![
                line((0.0, 0.0), (30.0, 0.0)),
                line((30.0, 0.0), (30.0, 30.0)),
                line((30.0, 30.0), (0.0, 30.0)),
                line((0.0, 30.0), (0.0, 0.0)),
                line((x1, -5.0), (x1, 35.0)),
                line((-5.0, 10.0), (35.0, 10.0)),
            ];
            Shape::new(crate::ShapeId(9), ShapeKind::Group { children: kids })
        };
        let g = grid(10.0);
        let red = Color::rgb8(255, 0, 0);
        let mut fills = Vec::new();
        assert!(paint_at(&g, &mut fills, Point::new(5.0, 5.0), Some(red)));
        let shapes = paint_shapes(&g, &fills);
        assert_eq!(shapes.len(), 1);
        let b = kurbo::Shape::bounding_box(&shapes[0].local_path());
        assert!(
            (b.x1 - 10.0).abs() < 1e-6 && (b.y1 - 10.0).abs() < 1e-6,
            "{b:?}"
        );
        // The line moves: the fill's edge goes with it.
        let moved = grid(15.0);
        let b = kurbo::Shape::bounding_box(&paint_shapes(&moved, &fills)[0].local_path());
        assert!((b.x1 - 15.0).abs() < 1e-6, "{b:?}");
        // Recolour, then remove.
        let blue = Color::rgb8(0, 0, 255);
        assert!(paint_at(&g, &mut fills, Point::new(2.0, 8.0), Some(blue)));
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].2, blue);
        assert!(paint_at(&g, &mut fills, Point::new(3.0, 3.0), None));
        assert!(fills.is_empty());
        assert!(!paint_at(&g, &mut fills, Point::new(50.0, 50.0), Some(red)));
        assert!(paint_shapes(&line((0.0, 0.0), (1.0, 1.0)), &[(0.0, 0.0, red)]).is_empty());
    }

    /// #4298: with the lines counted as wide as drawn, a thicker line
    /// makes the area it bounds smaller; the outline asked for is drawn
    /// round each area; and the fill under a point is found.
    #[test]
    fn live_paint_follows_line_widths_and_keeps_its_outline() {
        let square = |w: f64| {
            let mut kids = vec![
                line((0.0, 0.0), (30.0, 0.0)),
                line((30.0, 0.0), (30.0, 30.0)),
                line((30.0, 30.0), (0.0, 30.0)),
                line((0.0, 30.0), (0.0, 0.0)),
            ];
            for k in &mut kids {
                k.stroke = Some(Stroke::new(Color::BLACK, w));
            }
            Shape::new(crate::ShapeId(9), ShapeKind::Group { children: kids })
        };
        let red = Color::rgb8(255, 0, 0);
        let fills = vec![(15.0, 15.0, red)];
        let width = |g: &Shape, edges: bool| {
            let s = paint_shapes_with(g, &fills, None, edges);
            kurbo::Shape::bounding_box(&s[0].local_path()).width()
        };
        assert!((width(&square(1.0), false) - 30.0).abs() < 1e-6);
        assert!((width(&square(1.0), true) - 29.0).abs() < 0.05);
        assert!((width(&square(4.0), true) - 26.0).abs() < 0.05);
        let pen = Stroke::new(Color::rgb8(0, 0, 255), 0.5);
        let s = paint_shapes_with(&square(1.0), &fills, Some(&pen), true);
        assert_eq!(s[0].stroke.as_ref().map(|st| st.width), Some(0.5));
        assert_eq!(fill_at(&square(1.0), &fills, Point::new(3.0, 3.0), true), Some(0));
        assert_eq!(fill_at(&square(1.0), &fills, Point::new(40.0, 3.0), true), None);
        // A point the widened line now covers draws nothing.
        assert!(region_at_with(&square(4.0), Point::new(1.0, 15.0), true).is_none());
    }
}
