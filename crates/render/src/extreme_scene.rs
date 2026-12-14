//! Immutable direct-display scene. Split only between complete layers, so
//! unsupported paint never changes object order or disappears from the frame.
use super::{
    paper_pixels, shape_fill_rule, Affine, Document, Fill, FillRule, LCap, LJoin, PageId, PathEl,
    Rect, Shape, ShapeKind, Stroke,
};
use std::sync::Arc;
use tracedraw_core::style::{Arrowhead, OutlinePosition};
use vello_extreme::{
    kurbo::{Affine as Transform, BezPath, Cap, Join, Rect as Bounds, Shape as _, Stroke as Pen},
    peniko::{Color, Fill as Rule},
    Camera, Cmd, Index, Scene,
};

/// A complete page or a transparent suffix above a conventional underlay.
/// Build off the input thread and discard on a document or font change.
pub struct MapScene {
    paper: Option<Rect>,
    underlay: Option<Arc<Document>>,
    index: Index<'static>,
    styles: Vec<Style>,
}

struct Style {
    paint: Color,
    pen: Option<Pen>,
    rule: Rule,
}

fn simple_stroke(stroke: &Stroke) -> bool {
    stroke.width.is_finite()
        && stroke.width >= 0.
        && stroke.stretch == 1.
        && stroke.dash.is_empty()
        && stroke.widths.is_empty()
        && stroke.position == OutlinePosition::Center
        && !stroke.fill_along
        && stroke.fill.is_none()
        && stroke.painterly.is_none()
        && stroke.start_arrow == Arrowhead::None
        && stroke.end_arrow == Arrowhead::None
        && stroke.start_head.offset_mm() >= 0.
        && stroke.end_head_drawn().1.offset_mm() >= 0.
        && stroke.miter_ratio() <= 4.
}

fn supported(s: &Shape) -> bool {
    if !(0. ..=1.).contains(&s.opacity) || !s.transform.is_finite() || s.shadow.is_some()
        || !s.effects.is_empty() || s.raster_fx.is_some() || s.opacity_mask.is_some()
        || s.overprint_fill || s.overprint_outline || s.page_number.is_some() || s.toc.is_some()
        || !s.extra_fills.is_empty() || !s.extra_strokes.is_empty()
        || !matches!(s.fill, Fill::Solid(_) | Fill::None)
        || s.stroke.as_ref().is_some_and(|p| !simple_stroke(p) || s.transform != Affine::IDENTITY)
        // Keep isolated fill/stroke pairs, including behind-fill ordering, on the CPU.
        || (s.stroke.is_some() && !matches!(s.fill, Fill::None))
    {
        return false;
    }
    match &s.kind {
        ShapeKind::Path { .. }
        | ShapeKind::Rect { .. }
        | ShapeKind::Ellipse { .. }
        | ShapeKind::Polygon { .. } => true,
        ShapeKind::Text {
            spans,
            on_path: None,
            para,
            ..
        } => {
            s.stroke.is_none()
                && !para.vertical
                && !para.type_block
                && spans.iter().all(|run| {
                    run.fill.is_none()
                        && run.outline.is_none()
                        && run.background.is_none()
                        && !run.layout_only
                        && run.paint_opacity == Default::default()
                        && run.overprint_fill.is_none()
                        && run.overprint_outline.is_none()
                })
        }
        _ => false,
    }
}

fn convert_path(
    path: &super::BezPath,
    remaining: &mut usize,
    map: impl Fn(PathEl) -> PathEl,
) -> Option<BezPath> {
    *remaining = remaining.checked_sub(path.elements().len())?;
    let mut geometry = BezPath::with_capacity(path.elements().len());
    for el in path.elements() {
        match map(*el) {
            PathEl::MoveTo(p) => geometry.move_to((p.x, p.y)),
            PathEl::LineTo(p) => geometry.line_to((p.x, p.y)),
            PathEl::QuadTo(p, q) => geometry.quad_to((p.x, p.y), (q.x, q.y)),
            PathEl::CurveTo(p, q, r) => geometry.curve_to((p.x, p.y), (q.x, q.y), (r.x, r.y)),
            PathEl::ClosePath => geometry.close_path(),
        }
    }
    Some(geometry)
}

fn page_geometry(s: &Shape, remaining: &mut usize) -> Option<BezPath> {
    use tracedraw_core::document::{
        text_layout_shift,
        text_outline::{shared_outline, TextRequest},
    };
    if let ShapeKind::Path { path, .. } = &s.kind {
        return convert_path(path, remaining, |el| s.transform * el);
    }
    if let ShapeKind::Text {
        origin,
        on_path: None,
        ..
    } = &s.kind
    {
        if let Some(req) = TextRequest::from_kind(&s.kind) {
            if let Some(outline) = shared_outline(&req) {
                let shift =
                    text_layout_shift(*origin, req.frame, false, req.para.columns_from_right());
                // Match page_path rounding without cloning the cached glyphs.
                return convert_path(&outline, remaining, |el| s.transform * (shift * el));
            }
        }
    }
    convert_path(&s.page_path(), remaining, |el| el)
}

fn prepare(s: &Shape, fill_open: bool, remaining: &mut usize) -> Option<Option<(Cmd, Style)>> {
    let fill = match s.fill {
        Fill::Solid(c) if fill_open || !s.kind.is_open_curve() => Some(c),
        _ => None,
    };
    if s.opacity == 0. || (fill.is_none() && s.stroke.is_none()) {
        return Some(None);
    }
    let geometry = page_geometry(s, remaining)?;
    if geometry.elements().is_empty() {
        return Some(None);
    }
    let stroke = s.stroke.as_ref();
    let width = stroke.map_or(0., |p| p.width);
    let cmd = Cmd::new(geometry, width)?;
    let pen = stroke.map(|p| {
        let cap = match p.cap {
            LCap::Butt => Cap::Butt,
            LCap::Round => Cap::Round,
            LCap::Square => Cap::Square,
        };
        let join = match p.join {
            LJoin::Miter => Join::Miter,
            LJoin::Round => Join::Round,
            LJoin::Bevel => Join::Bevel,
        };
        Pen::new(width)
            .with_caps(cap)
            .with_join(join)
            .with_miter_limit(p.miter_ratio())
    });
    let [r, g, b] = fill.or_else(|| stroke.map(|p| p.color))?.to_rgb8();
    let paint = Color::from_rgba8(r, g, b, (s.opacity * 255.).round() as u8);
    let rule = match shape_fill_rule(s, false) {
        FillRule::Winding => Rule::NonZero,
        FillRule::EvenOdd => Rule::EvenOdd,
    };
    Some(Some((cmd, Style { paint, pen, rule })))
}

impl MapScene {
    pub fn new(doc: &Document, page: PageId) -> Option<Self> {
        let p = doc.page(page).ok()?;
        let rect = p.rect();
        if !rect.is_finite() || rect.width() <= 0. || rect.height() <= 0. {
            return None;
        }
        let mut start = p.layers.len();
        for (i, l) in p.layers.iter().enumerate().rev() {
            if l.visible && l.shapes.iter().any(|s| s.visible && !supported(s)) {
                break;
            }
            start = i;
        }
        let suffix = p.layers.get(start..)?;
        let mut commands = Vec::new();
        let mut styles = Vec::new();
        let mut remaining = 16_000_000usize;
        for s in suffix
            .iter()
            .filter(|l| l.visible)
            .flat_map(|l| l.shapes.iter())
            .filter(|s| s.visible)
        {
            if let Some((cmd, style)) = prepare(s, doc.metadata.fill_open_curves, &mut remaining)? {
                styles.push(style);
                commands.push(cmd);
            }
        }
        if commands.is_empty() {
            return None;
        }
        let mut underlay = start != 0 || p.background.is_some();
        for layer in doc.layers_for_page(page).ok()? {
            if layer.visible && doc.master.iter().any(|m| m.id == layer.id) {
                if layer.in_front {
                    return None;
                }
                underlay = true;
            }
        }
        let underlay = if underlay {
            let mut lower = doc.clone();
            for layer in lower.page_mut(page).ok()?.layers.get_mut(start..)? {
                layer.visible = false;
            }
            Some(Arc::new(lower))
        } else {
            None
        };
        Some(Self {
            paper: underlay.is_none().then_some(rect),
            underlay,
            index: Index::from_shared(commands.into()),
            styles,
        })
    }

    pub fn underlay(&self) -> Option<&Arc<Document>> {
        self.underlay.as_ref()
    }

    /// Camera coordinates are local to each render target, including padded tiles.
    pub fn draw(&self, scene: &mut Scene, w: u16, h: u16, c: Camera) {
        let z = c.zoom;
        if let Some(paper) = self.paper {
            let screen = Affine::new([z, 0., 0., -z, c.x, c.y]);
            let at = paper_pixels(screen.transform_rect_bbox(paper)).intersect(Rect::new(
                0.,
                0.,
                w.into(),
                h.into(),
            ));
            if at.area() > 0. {
                scene.set_transform(Transform::IDENTITY);
                scene.set_fill_rule(Rule::NonZero);
                scene.set_paint(Color::from_rgba8(255, 255, 255, 255));
                scene.fill_path(&Bounds::new(at.x0, at.y0, at.x1, at.y1).to_path(0.1));
            }
        }
        scene.set_transform(Transform::new([z, 0., 0., -z, c.x, c.y]));
        // Two pixels for the largest miter of a device hairline, plus AA.
        let view = Bounds::new(
            (-c.x - 4.) / z,
            (c.y - f64::from(h) - 4.) / z,
            (f64::from(w) - c.x + 4.) / z,
            (c.y + 4.) / z,
        );
        for id in self.index.query(view) {
            let (Some(cmd), Some(style)) = (self.index.commands().get(id), self.styles.get(id))
            else {
                continue;
            };
            let pad = 2. * cmd.stroke_width();
            let b = cmd.bounds().inflate(pad, pad);
            if b.x1 < view.x0 || b.x0 > view.x1 || b.y1 < view.y0 || b.y0 > view.y1 {
                continue;
            }
            scene.set_paint(style.paint);
            if let Some(pen) = &style.pen {
                let mut stroke = pen.clone();
                if stroke.width <= Stroke::HAIRLINE + 1e-9 || stroke.width * z < 1. {
                    stroke.width = 1. / z;
                }
                scene.set_stroke(stroke);
                scene.stroke_path(cmd.path());
            } else {
                scene.set_fill_rule(style.rule);
                scene.fill_path(cmd.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracedraw_core::{geometry::Size, Color as Ink, Layer, ShapeId};

    #[test]
    fn streamed_segments_preserve_page_coordinates_and_budget() {
        let mut path = super::super::BezPath::new();
        path.move_to((0.1, 0.2));
        path.line_to((1., 2.));
        path.quad_to((2., 3.), (4., 5.));
        path.curve_to((6., 7.), (8., 9.), (10., 11.));
        path.close_path();
        let shift = Affine::translate((134.7, -81.2));
        let transform = Affine::rotate(0.38) * Affine::scale_non_uniform(-1.2, 3.1);
        let expected = transform * (shift * path.clone());
        let mut budget = 5;
        let actual = convert_path(&path, &mut budget, |el| transform * (shift * el)).unwrap();
        assert_eq!(budget, 0);
        assert_eq!(actual, convert_path(&expected, &mut 5, |el| el).unwrap());
        assert!(convert_path(&path, &mut 4, |el| el).is_none());
    }

    fn square(id: u64, red: u8) -> Shape {
        let mut shape = Shape::new(
            ShapeId(id),
            ShapeKind::Rect {
                rect: Rect::new(2., 2., 12., 12.),
                radius: 0.,
                corners: None,
            },
        );
        shape.stroke = None;
        shape.fill = Fill::Solid(Ink::rgb8(red, 20, 50));
        shape.opacity = 0.5;
        shape
    }

    #[test]
    fn page_order_and_unsupported_top_are_atomic() {
        fn shareable<T: Send + Sync>() {}
        shareable::<MapScene>();
        let mut doc = Document::new("map", Size::new(40., 40.));
        let id = doc.pages[0].id;
        doc.pages[0].layers[0]
            .shapes
            .extend([square(1, 20), square(2, 40)]);
        let ready = MapScene::new(&doc, id).unwrap();
        assert!(ready.underlay().is_none());
        assert_eq!(ready.paper, Some(doc.pages[0].rect()));
        assert_eq!(ready.index.query(Bounds::new(0., 0., 15., 15.)), vec![0, 1]);
        assert_eq!(ready.styles[0].paint, Color::from_rgba8(20, 20, 50, 128));
        assert_eq!(ready.styles[1].paint, Color::from_rgba8(40, 20, 50, 128));
        doc.pages[0].layers[0].shapes[0].shadow = Some(Default::default());
        assert!(MapScene::new(&doc, id).is_none());
        let mut top = Layer::new(doc.ids_mut().layer(), "top");
        top.shapes.push(square(3, 70));
        doc.pages[0].layers.push(top);
        let split = MapScene::new(&doc, id).unwrap();
        assert!(split.paper.is_none());
        assert_eq!(split.styles.len(), 1);
        let lower = split.underlay().unwrap();
        assert!(lower.pages[0].layers[0].visible);
        assert!(!lower.pages[0].layers[1].visible);
        assert!(doc.pages[0].layers[1].visible);
        doc.pages[0].layers[1].shapes[0].stroke = Some(Stroke::default());
        assert!(MapScene::new(&doc, id).is_none());
    }

    #[test]
    #[ignore = "Requires TRACEDRAW_MAP_FIXTURE"]
    fn real_map_keeps_the_bitmap_and_live_effects_under_the_vector_suffix() {
        let bytes = std::fs::read(std::env::var_os("TRACEDRAW_MAP_FIXTURE").unwrap()).unwrap();
        let doc = Document::from_tdraw_bytes(&bytes).unwrap();
        let page = &doc.pages[0];
        let split = MapScene::new(&doc, page.id).unwrap();
        let lower = split.underlay().unwrap();
        assert_eq!(
            lower.pages[0]
                .layers
                .iter()
                .map(|l| l.visible)
                .collect::<Vec<_>>(),
            vec![true, true, false, false]
        );
        assert!(page.layers.iter().all(|l| l.visible));
        assert_eq!(split.styles.len(), 80_100);
        assert_eq!(split.styles.iter().filter(|s| s.pen.is_some()).count(), 100);
        let mut scene = Scene::new(256, 128);
        split.draw(
            &mut scene,
            256,
            128,
            Camera {
                zoom: 1.5,
                x: -206.,
                y: 1227.,
            },
        );
    }
}
