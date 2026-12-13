//! Exact tile-local selection for plain open strokes.

use super::{
    Affine, BezPath, Document, Fill, LineJoin, PageId, PathBuilder, PathEl, Point, Rect,
    Shape, ShapeId, ShapeKind, SkPath, SkStroke, Stroke,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

const BLOCK: usize = 64;
pub(super) const MIN_ELEMENTS: usize = 256;

struct Index {
    bounds: Rect,
    blocks: Vec<Rect>,
}

/// Shares the most recently prepared road geometry between immutable page snapshots.
/// Use one instance per canvas. Only one source snapshot is retained for exact comparison.
#[derive(Clone, Default)]
pub struct StablePanGeometry(Arc<Mutex<Option<Snapshot>>>);

#[derive(Clone)]
struct Snapshot {
    doc: Arc<Document>,
    page: PageId,
    strokes: Arc<PageStrokes>,
}

#[derive(Default)]
pub(super) struct PageStrokes {
    paths: HashMap<usize, Arc<Index>>,
    by_id: HashMap<ShapeId, (usize, usize, Arc<Index>)>,
}

const INDEX_BUDGET: usize = 16 * 1024 * 1024;

impl StablePanGeometry {
    pub(super) fn prepare(
        &self,
        doc: &Arc<Document>,
        page: PageId,
        cancel: &AtomicBool,
    ) -> Option<Arc<PageStrokes>> {
        let before = self.0.lock().ok()?.clone().filter(|s| s.page == page);
        if let Some(s) = &before {
            if Arc::ptr_eq(&s.doc, doc) {
                return Some(s.strokes.clone());
            }
        }
        let old_layers = before
            .as_ref()
            .and_then(|s| s.doc.layers_for_page(page).ok());
        let mut result = PageStrokes::default();
        let mut remaining = INDEX_BUDGET;
        for (l, layer) in doc.layers_for_page(page).ok()?.into_iter().enumerate() {
            if !layer.visible {
                continue;
            }
            for (i, shape) in layer.shapes.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let (
                    ShapeKind::Path {
                        path,
                        closed: _,
                    },
                    Some(stroke),
                ) = (&shape.kind, &shape.stroke)
                else {
                    continue;
                };
                let slots = path.elements().len();
                if !shape.visible || slots < MIN_ELEMENTS || !eligible(shape, stroke) {
                    continue;
                }
                let bytes = (slots - 1)
                    .div_ceil(BLOCK)
                    .saturating_mul(std::mem::size_of::<Rect>())
                    .saturating_add(256);
                if bytes > remaining {
                    continue;
                }
                let reusable =
                    before
                        .as_ref()
                        .zip(old_layers.as_ref())
                        .and_then(|(old, layers)| {
                            let (l, i, cached) = old.strokes.by_id.get(&shape.id)?;
                            let original = layers.get(*l)?.shapes.get(*i)?;
                            let ShapeKind::Path {
                                path: previous,
                                closed: _,
                            } = &original.kind
                            else {
                                return None;
                            };
                            (previous == path).then(|| cached.clone())
                        });
                let Some(entry) = reusable.or_else(|| index(path, cancel).map(Arc::new)) else {
                    continue;
                };
                remaining -= bytes;
                result
                    .paths
                    .insert(path.elements().as_ptr() as usize, entry.clone());
                result.by_id.insert(shape.id, (l, i, entry));
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let strokes = Arc::new(result);
        {
            let mut last = self.0.lock().ok()?;
            *last = (!strokes.paths.is_empty()).then(|| Snapshot {
                doc: Arc::clone(doc),
                page,
                strokes: strokes.clone(),
            });
        }
        Some(strokes)
    }
}

impl PageStrokes {
    pub(super) fn query(
        &self,
        p: &BezPath,
        page: Affine,
        screen: Affine,
        width: u32,
        height: u32,
        stroke: &SkStroke,
    ) -> Option<Option<SkPath>> {
        fit(
            p,
            self.paths.get(&(p.elements().as_ptr() as usize))?,
            page,
            screen,
            width,
            height,
            stroke,
        )
    }
}

fn index(path: &BezPath, cancel: &AtomicBool) -> Option<Index> {
    let els = path.elements();
    if els.len() < MIN_ELEMENTS {
        return None;
    }
    let Some(PathEl::MoveTo(mut last)) = els.first().copied() else {
        return None;
    };
    if !last.is_finite() {
        return None;
    }
    let first = last;
    let mut bounds = Rect::from_points(last, last);
    let mut blocks = Vec::with_capacity((els.len() - 1).div_ceil(BLOCK));
    for (i, block) in els[1..].chunks(BLOCK).enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let mut b = Rect::from_points(last, last);
        for (j, el) in block.iter().enumerate() {
            let (end, cs) = match *el {
                PathEl::LineTo(p) => (p, [None, None]),
                PathEl::QuadTo(c, p) => (p, [Some(c), None]),
                PathEl::CurveTo(c, d, p) => (p, [Some(c), Some(d)]),
                PathEl::ClosePath if 2 + i * BLOCK + j == els.len() => (first, [None, None]),
                _ => return None,
            };
            if !end.is_finite() {
                return None;
            }
            for q in cs.into_iter().flatten() {
                if !q.is_finite() {
                    return None;
                }
                b = b.union_pt(q);
            }
            b = b.union_pt(end);
            last = end;
        }
        bounds = bounds.union(b);
        blocks.push(b);
    }
    Some(Index { bounds, blocks })
}
pub(super) fn eligible(shape: &Shape, stroke: &Stroke) -> bool {
    use tracedraw_core::style::{Arrowhead, OutlinePosition};
    matches!(shape.fill, Fill::None)
        && shape.opacity > 0.
        && !shape.overprint_outline
        && shape.shadow.is_none()
        && shape.raster_fx.is_none()
        && shape.extra_fills.is_empty()
        && shape.extra_strokes.is_empty()
        && shape.effects.is_empty()
        && stroke.dash.is_empty()
        && stroke.widths.is_empty()
        && stroke.fill.is_none()
        && stroke.painterly.is_none()
        && stroke.stretch == 1.
        && !stroke.fill_along
        && stroke.position == OutlinePosition::Center
        && stroke.start_arrow == Arrowhead::None
        && stroke.end_arrow == Arrowhead::None
        && stroke.start_head.offset_mm() >= 0.
        && stroke.end_head_drawn().1.offset_mm() >= 0.
}
fn overlap(a: Rect, b: Rect) -> bool {
    a.x0 <= b.x1 && a.x1 >= b.x0 && a.y0 <= b.y1 && a.y1 >= b.y0
}
fn fit(
    p: &BezPath,
    ix: &Index,
    page: Affine,
    screen: Affine,
    width: u32,
    height: u32,
    stroke: &SkStroke,
) -> Option<Option<SkPath>> {
    if !stroke.width.is_finite()
        || stroke.width < 1.
        || stroke.width > 128.
        || !stroke.miter_limit.is_finite()
        || stroke.miter_limit > 16.
    {
        return None;
    }
    // Transform just the query back into local space. The 16px and
    // generous join reach keep artificial endpoints clear of the halo.
    let direct = screen * page;
    let a = direct.as_coeffs();
    let norm = a[..4].iter().fold(0f64, |m, v| m.max(v.abs()));
    if direct.determinant().abs() <= norm * norm * 1e-9 {
        return None;
    }
    let rb = direct.transform_rect_bbox(ix.bounds);
    if !rb.is_finite() {
        return None;
    }
    let bound = match stroke.line_join {
        LineJoin::Miter => f64::from(stroke.miter_limit.max(1.)),
        _ => 1.,
    };
    let margin = f64::from(stroke.width) * bound + 16.;
    let query = direct.inverse().transform_rect_bbox(
        Rect::new(0., 0., f64::from(width), f64::from(height)).inflate(margin, margin),
    );
    if !query.is_finite() {
        return None;
    }
    let els = p.elements();
    let total = els.len() - 1;
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (i, b) in ix.blocks.iter().enumerate() {
        if !overlap(*b, query) {
            continue;
        }
        let a = (1 + i * BLOCK).saturating_sub(2).max(1);
        let b = (1 + (i + 1) * BLOCK + 2).min(els.len());
        if let Some(last) = runs.last_mut() {
            if a <= last.1 {
                last.1 = b;
                continue;
            }
        }
        runs.push((a, b));
    }
    let retained = runs.iter().map(|(a, b)| b - a).sum::<usize>();
    if retained * 5 >= total * 4 {
        return None;
    }
    if runs.is_empty() {
        return Some(None);
    }
    let point = |x| {
        let x: Point = screen * (page * x);
        let xy = (x.x as f32, x.y as f32);
        (xy.0.is_finite() && xy.1.is_finite()).then_some(xy)
    };
    let mut pb = PathBuilder::new();
    let closed = matches!(els.last(), Some(PathEl::ClosePath));
    let wrap = closed && runs.len() > 1 && runs[0].0 == 1 && runs.last()?.1 == els.len();
    if wrap { runs.rotate_left(1); }
    let first = match els[0] { PathEl::MoveTo(p) => p, _ => return None };
    for (a, b) in runs {
        let p = match els[a - 1] {
            PathEl::MoveTo(p)
            | PathEl::LineTo(p)
            | PathEl::QuadTo(_, p)
            | PathEl::CurveTo(_, _, p) => p,
            _ => return None,
        };
        if !(wrap && a == 1) {
            let (x, y) = point(p)?;
            pb.move_to(x, y);
        }
        for &el in &els[a..b] {
            match el {
                PathEl::LineTo(p) => {
                    let (x, y) = point(p)?;
                    pb.line_to(x, y);
                }
                PathEl::QuadTo(c, p) => {
                    let (a, b) = point(c)?;
                    let (x, y) = point(p)?;
                    pb.quad_to(a, b, x, y);
                }
                PathEl::CurveTo(c, d, p) => {
                    let (a, b) = point(c)?;
                    let (c, d) = point(d)?;
                    let (x, y) = point(p)?;
                    pb.cubic_to(a, b, c, d, x, y);
                }
                PathEl::ClosePath => { let (x, y) = point(first)?; pb.line_to(x, y); }
                _ => return None,
            }
        }
    }
    pb.finish().map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::{Color, Paint, Pixmap, Transform};
    use tracedraw_core::Size;

    fn road(offset: f64, edited: bool) -> BezPath {
        let mut p = BezPath::new();
        p.move_to((-280., offset));
        for i in 1..600 {
            let x = f64::from(i);
            let y = offset + (x / 13.).sin() * 42. + if edited && i == 300 { 37. } else { 0. };
            p.line_to((1.5 * x - 280., y));
        }
        p
    }

    #[test]
    fn one_node_edit_reuses_other_stroke_indices() {
        let mut doc = Document::new("roads", Size::new(1200., 600.));
        let page = doc.pages[0].id;
        let layer = doc.layers_for_page(page).unwrap()[0].id;
        for i in 0..3 {
            let mut shape = Shape::new(
                doc.ids_mut().shape(),
                ShapeKind::Path {
                    path: road(f64::from(i) * 30., false),
                    closed: false,
                },
            );
            shape.fill = Fill::None;
            shape.stroke = Some(Stroke {
                width: 2.,
                ..Default::default()
            });
            doc.layer_mut(layer).unwrap().shapes.push(shape);
        }
        let doc = Arc::new(doc);
        let geometry = StablePanGeometry::default();
        let cancel = AtomicBool::new(false);
        let first = geometry.prepare(&doc, page, &cancel).unwrap();
        let mut edited = doc.as_ref().clone();
        edited.layer_mut(layer).unwrap().shapes[1].kind = ShapeKind::Path {
            path: road(30., true),
            closed: false,
        };
        let edited = Arc::new(edited);
        let stop = AtomicBool::new(true);
        assert!(geometry.prepare(&edited, page, &stop).is_none());
        let second = geometry.prepare(&edited, page, &cancel).unwrap();
        for (i, shape) in doc.layers_for_page(page).unwrap()[0]
            .shapes
            .iter()
            .enumerate()
        {
            assert_eq!(
                Arc::ptr_eq(&first.by_id[&shape.id].2, &second.by_id[&shape.id].2),
                i != 1
            );
        }

        // A previous snapshot's pixel cache must never serve the edited road.
        let prepared =
            crate::ProgressivePage::new_stable_pan_with_geometry(edited.clone(), page, geometry);
        let mut full = crate::ProgressivePage::new_stable_pan(edited.clone(), page);
        full.road_geometry = None;
        let options = crate::RenderOptions {
            width: 512,
            height: 256,
            view: crate::ViewTransform {
                origin_x: 75.,
                origin_y: 160.,
                zoom: 1.,
                stretch_y: 1.,
            },
            ..Default::default()
        };
        let render = |p: &crate::ProgressivePage| {
            let mut out = None;
            crate::visit_pan_patches(
                &edited,
                page,
                &options,
                &[[0, 0, 512, 256]],
                &cancel,
                Some(p),
                |_, pix| {
                    out = Some(pix.take());
                    Some(())
                },
            )
            .unwrap();
            out.unwrap()
        };
        assert_eq!(render(&prepared), render(&full));
    }

    #[test]
    fn distant_vertices_do_not_disable_closed_stroke_culling() {
        let mut path = BezPath::new();
        path.move_to((8., 8.));
        for x in 1..1024 { path.line_to((8. + f64::from(x) * 16., 16.)); }
        path.line_to((17000., 40.));
        path.close_path();
        let ix = index(&path, &AtomicBool::new(false)).unwrap();
        for cap in [tiny_skia::LineCap::Round, tiny_skia::LineCap::Square] {
            let stroke = SkStroke { width: 3., line_cap: cap, ..Default::default() };
            let reduced = fit(&path, &ix, Affine::IDENTITY, Affine::IDENTITY, 64, 64, &stroke);
            assert!(matches!(reduced, Some(Some(_))));
        }
    }

    #[test]
    fn uses_legacy_for_dense_geometry_and_unsupported_strokes() {
        let mut p = BezPath::new();
        p.move_to((150., 150.));
        for i in 1..300 {
            p.line_to((150. + f64::from(i % 21), 150. + f64::from(i % 13)));
        }
        let ix = index(&p, &AtomicBool::new(false)).unwrap();
        let stroke = SkStroke {
            width: 2.,
            ..Default::default()
        };
        assert!(fit(
            &p,
            &ix,
            Affine::IDENTITY,
            Affine::IDENTITY,
            288,
            288,
            &stroke
        )
        .is_none());
        let hair = SkStroke {
            width: 0.,
            ..Default::default()
        };
        assert!(fit(&p, &ix, Affine::IDENTITY, Affine::IDENTITY, 288, 288, &hair).is_none());
        let mut s = Shape::new(
            ShapeId(1),
            ShapeKind::Path {
                path: p,
                closed: false,
            },
        );
        s.fill = Fill::None;
        let dashed = Stroke {
            width: 2.,
            dash: vec![4., 4.],
            ..Default::default()
        };
        assert!(!eligible(&s, &dashed));
    }

    #[test]
    fn stroke_spans_match_original_pixels() {
        let mut optimized = 0;
        let mut changes = 0;
        let mut max = 0;
        for seed in 0..48 {
            let mut p = BezPath::new();
            let pt = |i: f64| {
                let t = i / 500.;
                let x = if seed % 3 == 0 {
                    840. * t - 220.
                } else {
                    135. + (t * std::f64::consts::TAU * (1 + seed % 7) as f64).sin() * 310.
                };
                let y = 145.
                    + (t * std::f64::consts::TAU * (1 + seed % 9) as f64 + 0.29 * seed as f64)
                        .sin()
                        * 220.;
                (x, y)
            };
            p.move_to(pt(0.));
            for i in 1..501 {
                let t = f64::from(i);
                match seed % 4 {
                    0 | 1 => p.line_to(pt(t)),
                    2 => p.quad_to(pt(t - 0.5), pt(t)),
                    _ => p.curve_to(pt(t - 2. / 3.), pt(t - 1. / 3.), pt(t)),
                }
            }
            let ix = index(&p, &AtomicBool::new(false)).unwrap();
            for dx in [0., -127.23, 124.31] {
                let page = Affine::rotate((seed % 7) as f64 * 0.091);
                let screen = Affine::translate((dx, 0.12));
                let reference = crate::to_sk_path(&(screen * (page * &p))).unwrap();
                for aa in [false, true] {
                    let mut paint = Paint::default();
                    paint.anti_alias = aa;
                    paint.set_color_rgba8(27, 222, 160, 255);
                    let stroke = SkStroke {
                        width: 1.1 + (seed % 6) as f32 * 5.,
                        miter_limit: 4.,
                        line_join: [LineJoin::Miter, LineJoin::Round, LineJoin::Bevel][seed % 3],
                        ..Default::default()
                    };
                    let Some(fast) = fit(&p, &ix, page, screen, 288, 288, &stroke) else {
                        continue;
                    };
                    optimized += 1;
                    let mut a = Pixmap::new(288, 288).unwrap();
                    a.fill(Color::from_rgba8(178, 35, 109, 238));
                    let mut b = a.clone();
                    a.stroke_path(&reference, &paint, &stroke, Transform::identity(), None);
                    if let Some(fast) = fast {
                        b.stroke_path(&fast, &paint, &stroke, Transform::identity(), None);
                    }
                    for (p, q) in a.data().chunks_exact(4).zip(b.data().chunks_exact(4)) {
                        if p != q {
                            changes += 1;
                            max = max
                                .max(p.iter().zip(q).map(|(x, y)| x.abs_diff(*y)).max().unwrap());
                        }
                    }
                }
            }
        }
        assert!(optimized >= 100);
        assert_eq!((changes, max), (0, 0));
    }
}
