//! Approximate geometry for transient canvas pan tiles, never for model or export.
use super::{road_strokes, BezPath, Document, PageId, PathEl, Point, ShapeKind};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
};

const MIN_OBJECTS: usize = 100;
const MIN_NODES: usize = 1_000_000;
const MIN_RASTER_PIXELS: u64 = 64_000_000;
const MAX_INPUT_NODES: usize = 6_000_000;
const MAX_OUTPUT_NODES: usize = 250_000;
const MAX_WORK: usize = 96_000_000;
const ERROR_PX: f64 = 0.25;

pub(super) struct PreviewStrokes(HashMap<usize, BezPath>);

impl PreviewStrokes {
    pub(super) fn find(&self, path: &BezPath) -> Option<&BezPath> {
        self.0.get(&(path.elements().as_ptr() as usize))
    }
}

pub(super) fn qualifies(doc: &Document, page: PageId) -> bool {
    let Ok(layers) = doc.layers_for_page(page) else {
        return false;
    };
    let (mut raster, mut count, mut nodes) = (false, 0usize, 0usize);
    for layer in layers.into_iter().filter(|layer| layer.visible) {
        for shape in layer.shapes.iter().filter(|shape| shape.visible) {
            match &shape.kind {
                ShapeKind::Bitmap {
                    width_px,
                    height_px,
                    ..
                } => {
                    raster |= u64::from(*width_px) * u64::from(*height_px) >= MIN_RASTER_PIXELS;
                }
                ShapeKind::Path {
                    path,
                    closed: false,
                } if path.elements().len() >= road_strokes::MIN_ELEMENTS
                    && shape
                        .stroke
                        .as_ref()
                        .is_some_and(|s| road_strokes::eligible(shape, s)) =>
                {
                    count += 1;
                    nodes = nodes.saturating_add(path.elements().len());
                }
                _ => {}
            }
            if raster && count >= MIN_OBJECTS && nodes >= MIN_NODES {
                return true;
            }
        }
    }
    false
}

pub(super) fn prepare(
    doc: &Document,
    page: PageId,
    zoom: f64,
    cancel: &AtomicBool,
) -> Option<PreviewStrokes> {
    if !zoom.is_finite() || zoom <= 0.0 {
        return None;
    }
    let mut raster = false;
    let mut paths = Vec::new();
    let mut nodes = 0usize;
    for layer in doc
        .layers_for_page(page)
        .ok()?
        .into_iter()
        .filter(|l| l.visible)
    {
        for shape in layer.shapes.iter().filter(|s| s.visible) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            match &shape.kind {
                ShapeKind::Bitmap {
                    width_px,
                    height_px,
                    ..
                } => {
                    raster |= u64::from(*width_px) * u64::from(*height_px) >= MIN_RASTER_PIXELS;
                }
                ShapeKind::Path {
                    path,
                    closed: false,
                } if path.elements().len() >= road_strokes::MIN_ELEMENTS
                    && shape
                        .stroke
                        .as_ref()
                        .is_some_and(|s| road_strokes::eligible(shape, s))
                    && matches!(path.elements().first(), Some(PathEl::MoveTo(_)))
                    && path.elements()[1..]
                        .iter()
                        .all(|el| matches!(el, PathEl::LineTo(_) | PathEl::QuadTo(..) | PathEl::CurveTo(..))) =>
                {
                    nodes = nodes.checked_add(path.elements().len())?;
                    if nodes > MAX_INPUT_NODES {
                        return None;
                    }
                    let c = shape.transform.as_coeffs();
                    // Frobenius norm bounds the linear transform's maximum stretch.
                    let norm = c[..4].iter().map(|x| x * x).sum::<f64>().sqrt();
                    let tolerance = ERROR_PX / (zoom * norm);
                    if tolerance.is_finite() && tolerance > 0.0 {
                        paths.push((path, tolerance));
                    }
                }
                _ => {}
            }
        }
    }
    if !raster || paths.len() < MIN_OBJECTS || nodes < MIN_NODES {
        return None;
    }
    let mut out = HashMap::new();
    let mut output_nodes = 0usize;
    let mut work = MAX_WORK;
    for (p, tolerance) in paths {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let curved = p.elements().iter().any(|el| matches!(el, PathEl::QuadTo(..) | PathEl::CurveTo(..)));
        let error = if curved { tolerance * 0.5 } else { tolerance };
        let Some(points) = preview_points(p, error, cancel, &mut work) else {
            if cancel.load(Ordering::Relaxed) || work == 0 { return None; }
            continue;
        };
        let simplified = simplify(&points, error, cancel, &mut work)?;
        if simplified.elements().len() * 4 > p.elements().len() {
            continue;
        }
        output_nodes = output_nodes.checked_add(simplified.elements().len())?;
        if output_nodes > MAX_OUTPUT_NODES {
            return None;
        }
        out.insert(p.elements().as_ptr() as usize, simplified);
    }
    // Do not start a second render for a handful of simplified objects.
    (out.len() >= MIN_OBJECTS && !cancel.load(Ordering::Relaxed)).then_some(PreviewStrokes(out))
}

// Subdivide only until both controls lie within the tolerance of the finite
// chord. The convex hull then bounds the whole curve. Reserve the other half
// of the screen error for polyline simplification.
fn preview_points(path: &BezPath, error: f64, cancel: &AtomicBool, work: &mut usize) -> Option<Vec<Point>> {
    use tracedraw_core::geometry::{ParamCurve, PathSeg};
    let PathEl::MoveTo(first) = *path.elements().first()? else { return None };
    if !first.is_finite() { return None; }
    let mut points = vec![first];
    let mut stack = Vec::new();
    for seg in path.segments() {
        stack.push((seg, 0));
        while let Some((s, depth)) = stack.pop() {
            if *work == 0 || cancel.load(Ordering::Relaxed) { return None; }
            *work -= 1;
            let a = s.start();
            let b = s.end();
            if !a.is_finite() || !b.is_finite() { return None; }
            let close = |q: Point| {
                let d = b - a;
                let t = if d.dot(d) == 0. { 0. } else { ((q-a).dot(d) / d.dot(d)).clamp(0., 1.) };
                (q - (a + d*t)).hypot() <= error
            };
            let flat = match s {
                PathSeg::Line(_) => true,
                PathSeg::Quad(q) => close(q.p1),
                PathSeg::Cubic(c) => close(c.p1) && close(c.p2),
            };
            if flat {
                if points.len() >= MAX_INPUT_NODES { return None; }
                points.push(b);
            } else {
                if depth >= 24 { return None; }
                let (l, r) = s.subdivide();
                stack.push((r, depth + 1));
                stack.push((l, depth + 1));
            }
        }
    }
    Some(points)
}

fn simplify(
    points: &[Point],
    error: f64,
    cancel: &AtomicBool,
    work: &mut usize,
) -> Option<BezPath> {
    let last = points.len().checked_sub(1)?;
    if last == 0 {
        return None;
    }
    let mut keep = vec![false; points.len()];
    keep[0] = true;
    keep[last] = true;
    // Keep regularly spaced source anchors. Connected roads and operations
    // needing exact joins must use the original after motion settles.
    let mut stack = Vec::new();
    for a in (0..last).step_by(1024) {
        let b = (a + 1024).min(last);
        keep[b] = true;
        stack.push((a, b));
    }
    while let Some((a, b)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        *work = work.checked_sub(b - a)?;
        let from = points[a];
        let d = points[b] - from;
        let d2 = d.dot(d);
        if !d2.is_finite() {
            return None;
        }
        let mut max = error * error;
        let mut split = None;
        for (i, &p) in points.iter().enumerate().take(b).skip(a + 1) {
            let t = if d2 == 0.0 {
                0.0
            } else {
                ((p - from).dot(d) / d2).clamp(0.0, 1.0)
            };
            let v = p - (from + d * t);
            let dist = v.dot(v);
            if !dist.is_finite() {
                return None;
            }
            if dist > max {
                max = dist;
                split = Some(i);
            }
        }
        if let Some(i) = split {
            keep[i] = true;
            stack.push((a, i));
            stack.push((i, b));
        }
    }
    let mut out = BezPath::new();
    out.move_to(points[0]);
    for (i, &p) in points.iter().enumerate().skip(1) {
        if keep[i] {
            out.line_to(p);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Fill, Rect, Shape, Stroke};
    use tracedraw_core::Size;

    #[test]
    fn automatic_preview_requires_all_three_thresholds() {
        let mut doc = Document::new("preview", Size::new(100., 100.));
        let page = doc.pages[0].id;
        let layer = doc.layers_for_page(page).unwrap()[0].id;
        let mut path = BezPath::new();
        path.move_to((0., 0.));
        for i in 1..10_000 {
            path.line_to((f64::from(i) / 100., 10.));
        }
        for _ in 0..MIN_OBJECTS {
            let mut shape = Shape::new(
                doc.ids_mut().shape(),
                ShapeKind::Path {
                    path: path.clone(),
                    closed: false,
                },
            );
            shape.fill = Fill::None;
            shape.stroke = Some(Stroke {
                width: 1.,
                ..Default::default()
            });
            doc.layer_mut(layer).unwrap().shapes.push(shape);
        }
        assert!(!qualifies(&doc, page));
        let img = Shape::new(
            doc.ids_mut().shape(),
            ShapeKind::Bitmap {
                rect: Rect::new(0., 0., 100., 100.),
                width_px: 8_000,
                height_px: 8_000,
                png: Vec::new().into(),
                fx: None,
            },
        );
        doc.layer_mut(layer).unwrap().shapes.push(img);
        assert!(qualifies(&doc, page));
        doc.layer_mut(layer).unwrap().shapes[0].visible = false;
        assert!(!qualifies(&doc, page));
    }

    #[test]
    fn simplifier_keeps_corners_above_tolerance_and_real_endpoints() {
        let points =
            [(0., 0.), (1., 0.22), (2., 0.8), (3., 0.22), (4., 0.)].map(|(x, y)| Point::new(x, y));
        let result = simplify(&points, 0.25, &AtomicBool::new(false), &mut 100).unwrap();
        assert_eq!(
            result.elements(),
            &[
                PathEl::MoveTo(points[0]),
                PathEl::LineTo(points[2]),
                PathEl::LineTo(points[4])
            ],
        );
    }
}
