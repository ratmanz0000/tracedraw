//! Direct-display scene with a contiguous vector suffix and optional
//! non-overlapping primitives from the adjacent effects layer.
#[path = "extreme_labels.rs"]
mod labels;
pub use labels::LabelCache;
#[path = "extreme_atlas.rs"]
mod atlas;
pub(super) use labels::preparing_underlay;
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
    atlas: atlas::Labels,
    promoted: Option<Promotion>,
    paper: Option<Rect>,
    underlay: Option<Arc<Document>>,
    index: Index<'static>,
    text: Option<TextLayer>,
    styles: Vec<Style>,
}

// Each index owns its commands. The original style ids also give the
// painter order for translucent labels interleaved with linework.
struct TextLayer {
    index: Index<'static>,
    text_ids: Vec<usize>,
    vector_ids: Vec<usize>,
}

fn ordered_candidates<'a>(
    vectors: &'a Index<'static>,
    text: Option<&'a TextLayer>,
    view: Bounds,
    first: usize,
) -> impl Iterator<Item = (usize, &'a Index<'static>, usize)> + 'a {
    // The skipped effects prefix contains only vector commands.
    let mut paths = vectors.query_from(view, first).filter_map(move |local| {
        let id = if let Some(layer) = text { *layer.vector_ids.get(local)? } else { local };
        Some((id, vectors, local))
    }).peekable();
    let mut labels = text.into_iter().flat_map(move |layer| {
        layer.index.query_from(view, 0).filter_map(move |local| {
            Some((*layer.text_ids.get(local)?, &layer.index, local))
        })
    }).peekable();
    std::iter::from_fn(move || match (paths.peek(), labels.peek()) {
        (Some(a), Some(b)) if a.0 < b.0 => paths.next(),
        (_, Some(_)) => labels.next(),
        _ => paths.next(),
    })
}

/// Opaque full-page image below an independently compositable CPU layer.
/// Keep the original underlay available for unsupported scales and devices.
pub struct BitmapBase {
    png: tracedraw_core::SharedBytes,
    original: Option<(tracedraw_core::SharedBytes, Vec<vello_extreme::ColorMatrix>)>,
    size: (u32, u32),
    pub rect: Rect,
    page: PageId,
}

fn independent(s: &Shape) -> bool {
    use tracedraw_core::live::{Effect, MergeMode};
    matches!(s.kind, ShapeKind::Rect { .. } | ShapeKind::Ellipse { .. } | ShapeKind::Polygon { .. } | ShapeKind::Path { .. })
        && matches!(s.fill, Fill::Solid(_) | Fill::None)
        && !s.overprint_fill && !s.overprint_outline
        && s.opacity_mask.is_none() && s.raster_fx.is_none()
        && s.extra_fills.is_empty() && s.extra_strokes.is_empty()
        && s.stroke.as_ref().is_none_or(|p| p.fill.is_none() && p.painterly.is_none())
        // Black multiply and black source-over both attenuate by 1 - alpha.
        && s.shadow.as_ref().is_none_or(|sh| sh.merge == MergeMode::Normal ||
            (sh.merge == MergeMode::Multiply && sh.color == tracedraw_core::Color::BLACK))
        && s.effects.iter().all(|fx| matches!(fx, Effect::Contour { .. } | Effect::GaussianBlur { .. } | Effect::Grain { .. }))
}

// A group can stay on the CPU without retaining the GPU suffix. This
// checks references only. It must not relax bitmap compositing eligibility.
fn independent_group_block(s: &Shape, depth: usize) -> bool {
    if depth >= 32 || s.content_link.is_some() || s.live_area.is_some()
        || s.toc.is_some() || s.page_number.is_some()
    {
        return false;
    }
    match &s.kind {
        ShapeKind::Group { children } => {
            s.effects.is_empty() && s.shadow.is_none() && s.group_look.is_none()
                && s.opacity_mask.is_none() && s.raster_fx.is_none()
                && s.extra_fills.is_empty() && s.extra_strokes.is_empty()
                && !s.overprint_fill && !s.overprint_outline
                && matches!(s.fill, Fill::None | Fill::Solid(_))
                && s.stroke.as_ref().is_none_or(|p| p.fill.is_none() && p.painterly.is_none())
                && children.iter().all(|c| independent_group_block(c, depth + 1))
        }
        _ => independent(s),
    }
}

fn bitmap_matrices(
    effects: &[tracedraw_core::BitmapEffect],
) -> Option<Vec<vello_extreme::ColorMatrix>> {
    use vello_extreme::{ColorMatrix, MatrixPass};
    let mut matrices = Vec::new();
    for fx in effects.iter().filter(|e| e.visible) {
        if matrices.len() == MatrixPass::LIMIT || fx.params.values().any(|v| !v.is_finite()) {
            return None;
        }
        let matrix = match fx.id.as_str() {
            "invert_colors" => ColorMatrix::INVERT,
            "desaturate" => ColorMatrix::DESATURATE,
            "channel_mixer" => {
                let mut m = ColorMatrix::IDENTITY;
                let mono = fx.params.get("monochrome").is_some_and(|v| *v != 0.);
                let channels = ["red", "green", "blue"];
                for (row, output) in m.0.iter_mut().zip(channels) {
                    let output = if mono { "red" } else { output };
                    for (value, input) in row.iter_mut().zip(channels) {
                        let default = if output == input { 100. } else { 0. };
                        let percent = fx
                            .params
                            .get(&format!("{output}_{input}"))
                            .copied()
                            .unwrap_or(default);
                        *value = percent.clamp(-200., 200.).round() as f32 / 100.;
                    }
                }
                m
            }
            _ => return None,
        };
        matrices.push(matrix);
    }
    (!matrices.is_empty()).then_some(matrices)
}

impl BitmapBase {
    pub fn split(doc: &Document, page: PageId) -> Option<Self> {
        Self::split_impl(doc, page, false, None)
    }

    pub fn split_filters(doc: &Document, page: PageId) -> Option<Self> {
        Self::split_impl(doc, page, true, None)
    }

    fn split_impl(
        doc: &Document,
        page: PageId,
        filters: bool,
        end: Option<usize>,
    ) -> Option<Self> {
        let p = doc.page(page).ok()?;
        if p.background.is_some() || !doc.master.is_empty() {
            return None;
        }
        // Testing the prefix is equivalent to hiding the suffix in a clone.
        let layers = p.layers.get(..end.unwrap_or(p.layers.len()))?;
        let (first, rest) = layers.split_first()?;
        let [s] = first.shapes.as_slice() else {
            return None;
        };
        let ShapeKind::Bitmap {
            rect,
            width_px,
            height_px,
            png,
            fx,
        } = &s.kind
        else {
            return None;
        };
        let original = if let Some(stack) = fx {
            if !filters
                || stack.rect != *rect
                || stack.width_px != *width_px
                || stack.height_px != *height_px
                || !stack.png.starts_with(b"\x89PNG\r\n\x1a\n")
                || stack.png.get(16..24)? != png.get(16..24)?
                || !matches!(stack.png.get(24..26)?, [8, 2 | 6])
            {
                return None;
            }
            Some((stack.png.clone(), bitmap_matrices(&stack.effects)?))
        } else {
            None
        };
        if !first.visible
            || !s.visible
            || s.transform != Affine::IDENTITY
            || *rect != p.rect()
            || rect.width() <= 0.
            || rect.height() <= 0.
            || !rect.is_finite()
            || s.opacity != 1.
            || s.bitmap_alpha_fill
            || s.stroke.is_some()
            || s.shadow.is_some()
            || s.opacity_mask.is_some()
            || s.overprint_fill
            || s.overprint_outline
            || !s.extra_fills.is_empty()
            || !s.extra_strokes.is_empty()
            || !s.effects.is_empty()
            || s.raster_fx.is_some()
            || *width_px == 0
            || *height_px == 0
            || !png.starts_with(b"\x89PNG\r\n\x1a\n")
            || !(png.get(24..26)? == [8, 2] || (original.is_some() && png.get(24..26)? == [8, 6]))
            || png.get(16..20)? != width_px.to_be_bytes()
            || png.get(20..24)? != height_px.to_be_bytes()
            || rest
                .iter()
                .filter(|l| l.visible)
                .flat_map(|l| &l.shapes)
                .any(|s| s.visible && !independent(s)
                    && !(end.is_some() && matches!(s.kind, ShapeKind::Group { .. })
                        && independent_group_block(s, 0)))
        {
            return None;
        }
        Some(Self {
            original,
            png: png.clone(),
            size: (*width_px, *height_px),
            rect: *rect,
            page,
        })
    }

    /// Reuse the worker's private snapshot until both modes are needed.
    pub fn set_cpu_bitmap(&self, lower: &mut Arc<Document>, visible: bool) -> Option<()> {
        Arc::make_mut(lower)
            .page_mut(self.page)
            .ok()?
            .layers
            .first_mut()?
            .visible = visible;
        Some(())
    }

    /// Prepare the unfiltered source for compact windows at high zoom.
    pub fn warm_source(&self) {
        if self.original.is_none() {
            crate::bitmap_tiles::warm_source(&self.png, self.size.0, self.size.1);
        }
    }

    pub fn level(&self, zoom: f64, limit: u32) -> Option<u32> {
        let (w, h) = self.size;
        let level = super::bitmap_level(Affine::scale_non_uniform(
            zoom * self.rect.width() / f64::from(w),
            zoom * self.rect.height() / f64::from(h),
        ));
        let div = 1u32.checked_shl(level)?;
        let (w, h) = (w.div_ceil(div), h.div_ceil(div));
        (w.max(h) <= limit && u64::from(w) * u64::from(h) <= 16 * 1024 * 1024).then_some(level)
    }

    pub fn matrices(&self, level: u32) -> Option<&[vello_extreme::ColorMatrix]> {
        self.original
            .as_ref()
            .filter(|_| level == 0)
            .map(|(_, chain)| chain.as_slice())
    }

    pub fn pixels(&self, level: u32, sharpen: bool) -> Option<Arc<tiny_skia::Pixmap>> {
        // Clipping and rounding must precede mip reduction. Reduced levels
        // use the document's already processed PNG, with no second filter.
        let png = self
            .original
            .as_ref()
            .filter(|_| level == 0)
            .map_or(&self.png, |(src, _)| src);
        let image = super::image_cache::decode_level_sharpened(png, level, sharpen, None)?;
        // A truecolour PNG may still have a tRNS chunk.
        image
            .pixels()
            .iter()
            .all(|p| p.alpha() == 255)
            .then_some(image)
    }
}

// Only translated fills can carry state across commands. A stroke, a layer
// or a regular fill always starts with the page transform restored.
#[derive(Default)]
struct PlacementRun {
    last: Option<(Color, Rule)>,
}

impl PlacementRun {
    fn set(&mut self, paint: Color, rule: Rule) -> bool {
        self.last.replace((paint, rule)) != Some((paint, rule))
    }

    fn finish(&mut self) -> bool {
        self.last.take().is_some()
    }
}

struct Style {
    shift: vello_extreme::kurbo::Vec2,
    paint: Color,
    pair: Option<(Color, bool, f32)>,
    pen: Option<Pen>,
    hairline: bool,
    round_road: bool,
    thin_road: bool,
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

fn translation_only(t: Affine) -> bool {
    t.is_finite() && matches!(t.as_coeffs(), [1., 0., 0., 1., _, _])
}

// Geometry is already in page coordinates. Keep the pen circular and apply
// the CPU renderer's determinant scale only to object-relative outlines.
fn page_width(t: Affine, pen: &Stroke) -> Option<f64> {
    if translation_only(t) {
        return Some(pen.width);
    }
    let [a, b, c, d, _, _] = t.as_coeffs();
    let det = a * d - b * c;
    let sign = det.signum();
    let tolerance = 1e-12 * a.abs().max(b.abs());
    if !t.is_finite() || !det.is_finite() || det == 0.
        || (a - sign * d).abs() > tolerance || (b + sign * c).abs() > tolerance
    {
        return None;
    }
    let width = if pen.scale_with_object && pen.width > Stroke::HAIRLINE + 1e-9 {
        pen.width * det.abs().sqrt().max(1e-6)
    } else {
        pen.width
    };
    width.is_finite().then_some(width)
}

fn supported(s: &Shape) -> bool {
    if !(0. ..=1.).contains(&s.opacity)
        || !s.transform.is_finite()
        || s.shadow.is_some()
        || !s.effects.is_empty()
        || s.raster_fx.is_some()
        || s.opacity_mask.is_some()
        || s.overprint_fill
        || s.overprint_outline
        || s.page_number.is_some()
        || s.toc.is_some()
        || s.scale_grid.is_some()
        || !s.extra_fills.is_empty()
        || !s.extra_strokes.is_empty()
        || !matches!(s.fill, Fill::Solid(_) | Fill::None)
        || s.stroke
            .as_ref()
            .is_some_and(|p| !simple_stroke(p) || page_width(s.transform, p).is_none())
        || (s.stroke.is_some() && !matches!(s.fill, Fill::None) && s.kind.is_open_curve())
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

// A standalone split must repay its snapshot. An existing isolated
// underlay can share a shorter tail. Never cross an unsupported object.
const MIN_VECTOR_TAIL: usize = 256;

fn vector_tail(shapes: &[Shape], minimum: usize) -> Option<usize> {
    let cut = shapes.iter().rposition(|s| s.visible && !supported(s))? + 1;
    shapes.get(cut..)?.iter().filter(|s| s.visible).nth(minimum.checked_sub(1)?)?;
    shapes.iter().filter(|s| s.visible).all(|s| {
        independent(s) || (matches!(s.kind, ShapeKind::Text { .. }) && supported(s))
    }).then_some(cut)
}

fn trace_blockers(shapes: &[Shape], cut: Option<usize>) {
    let mut counts = std::collections::BTreeMap::new();
    for s in shapes.iter().filter(|s| s.visible && !supported(s)) {
        let kind = match s.kind {
            ShapeKind::Text { .. } => "text",
            ShapeKind::Path { .. } => "path",
            ShapeKind::Rect { .. } => "rect",
            ShapeKind::Ellipse { .. } => "ellipse",
            ShapeKind::Polygon { .. } => "polygon",
            _ => "other",
        };
        let reason = if !s.transform.is_finite() || !(0. ..=1.).contains(&s.opacity) {
            "invalid-input"
        } else if s.shadow.is_some() {
            "shadow"
        } else if !s.effects.is_empty() || s.raster_fx.is_some() {
            "effect"
        } else if s.opacity_mask.is_some() || s.overprint_fill || s.overprint_outline {
            "mask-or-overprint"
        } else if !matches!(s.fill, Fill::Solid(_) | Fill::None) || !s.extra_fills.is_empty() {
            "fill"
        } else if !s.extra_strokes.is_empty() || s.stroke.as_ref().is_some_and(|p| !simple_stroke(p)) {
            "stroke"
        } else if s.stroke.as_ref().is_some_and(|p| page_width(s.transform, p).is_none()) {
            "stroke-transform"
        } else {
            "geometry-or-layout"
        };
        *counts.entry((kind, reason)).or_insert(0usize) += 1;
    }
    log::info!(target: "tracedraw::edge_trace", "extreme blocking_layer cut={cut:?} blockers={counts:?}");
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
    // Extra segment joins change subpixel stroke coverage. Only refine fills.
    if s.stroke.is_none() && matches!(s.kind, ShapeKind::Ellipse { arc: None, .. }) {
        use tracedraw_core::geometry::{CubicBez, ParamCurve};
        let path = s.page_path();
        let extra = path
            .elements()
            .iter()
            .filter(|el| matches!(el, PathEl::CurveTo(..)))
            .count()
            .checked_mul(3)?;
        let count = path.elements().len().checked_add(extra)?;
        *remaining = remaining.checked_sub(count)?;
        let mut out = BezPath::with_capacity(count);
        let mut from = None;
        // Small ellipses lose coverage when entire quarters flatten to a
        // chord. Exact subcurves preserve tangents at every zoom level.
        for el in path.elements() {
            match *el {
                PathEl::MoveTo(p) => {
                    out.move_to((p.x, p.y));
                    from = Some(p);
                }
                PathEl::CurveTo(b, c, d) => {
                    let curve = CubicBez::new(from?, b, c, d);
                    for i in 0..4 {
                        let t = f64::from(i) * 0.25;
                        let q = curve.subsegment(t..t + 0.25);
                        out.curve_to((q.p1.x, q.p1.y), (q.p2.x, q.p2.y), (q.p3.x, q.p3.y));
                    }
                    from = Some(d);
                }
                PathEl::ClosePath => out.close_path(),
                _ => return None,
            }
        }
        return Some(out);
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

#[derive(Default)]
struct Instances(std::collections::HashMap<usize, Cmd>);

impl Instances {
    fn place(&mut self, path: Arc<BezPath>, shift: vello_extreme::kurbo::Vec2) -> Option<Cmd> {
        // Each entry retains the Arc, so its address cannot be recycled
        // during this build. No text or font state survives a new scene.
        let id = Arc::as_ptr(&path) as usize;
        if let Some(cmd) = self.0.get(&id) {
            return cmd.translated_fill(shift);
        }
        let cmd = Cmd::from_shared(path, 0.)?;
        let placed = cmd.translated_fill(shift)?;
        self.0.insert(id, cmd);
        Some(placed)
    }
}

fn prepare(s: &Shape, fill_open: bool, remaining: &mut usize) -> Option<Option<(Cmd, Style)>> {
    prepare_instance(s, fill_open, remaining, None, None)
}

fn prepare_instance(
    s: &Shape,
    fill_open: bool,
    remaining: &mut usize,
    instances: Option<&mut Instances>,
    prefetched: Option<&Cmd>,
) -> Option<Option<(Cmd, Style)>> {
    use tracedraw_core::document::{text_layout_shift, text_outline::{shared_outline, TextRequest}};
    let fill = match s.fill {
        Fill::Solid(c) if fill_open || !s.kind.is_open_curve() => Some(c),
        _ => None,
    };
    if s.opacity == 0. || (fill.is_none() && s.stroke.is_none()) {
        return Some(None);
    }
    let stroke = s.stroke.as_ref();
    let width = match stroke {
        Some(p) => page_width(s.transform, p)?,
        None => 0.,
    };
    let mut shift = vello_extreme::kurbo::Vec2::ZERO;
    let shared = instances.filter(|_| prefetched.is_none()).and_then(|cache| {
        let ShapeKind::Text { origin, on_path: None, .. } = &s.kind else { return None };
        if !translation_only(s.transform) || stroke.is_some() {
            return None;
        }
        let req = TextRequest::from_kind(&s.kind)?;
        let path = shared_outline(&req)?;
        shift = (s.transform * text_layout_shift(*origin, req.frame, false, req.para.columns_from_right())).translation();
        Some((cache, path))
    });
    let cmd = if let Some(command) = prefetched {
        let ShapeKind::Text { origin, on_path: None, .. } = &s.kind else { return None };
        let req = TextRequest::from_kind(&s.kind)?;
        shift = (s.transform * text_layout_shift(*origin, req.frame, false, req.para.columns_from_right())).translation();
        *remaining = remaining.checked_sub(command.path().elements().len())?;
        command.translated_fill(shift)?
    } else if let Some((cache, path)) = shared {
        if path.elements().is_empty() {
            return Some(None);
        }
        *remaining = remaining.checked_sub(path.elements().len())?;
        cache.place(path, shift)?
    } else {
        let geometry = page_geometry(s, remaining)?;
        if geometry.elements().is_empty() {
            return Some(None);
        }
        Cmd::new(geometry, width)?
    };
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
    let pair = fill.zip(stroke).map(|(_, p)| {
        let [r, g, b] = p.color.to_rgb8();
        (
            Color::from_rgba8(r, g, b, 255),
            p.behind_fill,
            s.opacity as f32,
        )
    });
    let alpha = if pair.is_some() {
        255
    } else {
        (s.opacity * 255.).round() as u8
    };
    let paint = Color::from_rgba8(r, g, b, alpha);
    let rule = match shape_fill_rule(s, false) {
        FillRule::Winding => Rule::NonZero,
        FillRule::EvenOdd => Rule::EvenOdd,
    };
    Some(Some((
        cmd,
        Style {
            shift,
            paint,
            pair,
            pen,
            hairline: stroke.is_some_and(|p| p.width <= Stroke::HAIRLINE + 1e-9),
            thin_road: fill.is_none() && stroke.is_some_and(|p| {
                matches!(p.cap, LCap::Butt) && matches!(p.join, LJoin::Miter)
            }),
            round_road: fill.is_none() && stroke.is_some_and(|p| {
                matches!(p.cap, LCap::Round) && matches!(p.join, LJoin::Round)
            }),
            rule,
        },
    )))
}

const MIN_MIXED_ZOOM: f64 = 1.25;

struct Promotion {
    layer: usize,
    blur: f64,
    filters: std::collections::HashMap<usize, Gaussian>,
    radius: f64,
    selected: Vec<bool>,
    commands: usize,
}

struct Gaussian {
    radius: f64,
    cast: Option<(Transform, Color)>,
}

// The coarse index expands in every direction by the largest shadow
// offset. Use the actual two footprints before allocating an effect layer.
// Keep the same conservative blur guard as the mixed-scene builder.
fn effect_visible(body: Bounds, cast: Option<Transform>, view: Bounds) -> bool {
    let guard = 6. / MIN_MIXED_ZOOM;
    let overlaps = |r: Bounds| {
        let r = r.inflate(guard, guard);
        !(r.x1 < view.x0 || r.x0 > view.x1 || r.y1 < view.y0 || r.y0 > view.y1)
    };
    overlaps(body) || cast.is_some_and(|t| overlaps(t.transform_rect_bbox(body)))
}

#[test]
fn filter_culling_preserves_detached_cast_and_blur_fringe() {
    let body = Bounds::new(0., 0., 10., 10.);
    let cast = Some(Transform::translate((100., 0.)));
    assert!(effect_visible(body, cast, Bounds::new(101., 1., 105., 5.)));
    assert!(effect_visible(body, cast, Bounds::new(11., 1., 12., 5.)));
    assert!(!effect_visible(body, cast, Bounds::new(45., 1., 55., 5.)));
}

fn small_gaussian(s: &Shape) -> Option<f64> {
    let [tracedraw_core::live::Effect::GaussianBlur { radius, pins }] = s.effects.as_slice() else {
        return None;
    };
    (pins.is_empty()
        && radius.is_finite()
        && *radius > 0.
        && *radius <= 0.5
        && s.opacity == 1.
        && s.stroke.is_none()
        && matches!(s.fill, Fill::Solid(_))
        && s.page_number.is_none()
        && s.toc.is_none()
        && s.scale_grid.is_none()
        && s.shadow.is_none_or(|sh| {
            sh.perspective.is_none()
                && (0.0..=1.0).contains(&sh.opacity)
                && (0.0..=0.4).contains(&sh.blur)
        }))
    .then_some(*radius)
}

// Bound paint in document space at the smallest supported scale. Half a
// pixel on each side prevents moving two paints that cover the same sample.
fn footprint(s: &Shape) -> Option<Rect> {
    use tracedraw_core::live::Effect;
    if !independent(s)
        || s.transform != Affine::IDENTITY
        || s.effects.len() > 1
        || s.stroke.as_ref().is_some_and(|st| !simple_stroke(st))
    {
        return None;
    }
    let b = match &s.kind {
        ShapeKind::Rect {
            rect,
            corners: None,
            ..
        }
        | ShapeKind::Ellipse { rect, arc: None } => *rect,
        ShapeKind::Polygon {
            complex: None,
            twist: 0.,
            bend: 0.,
            ..
        } => s.bounds(),
        _ => return None,
    };
    let pixel = 1. / MIN_MIXED_ZOOM;
    let pad = 0.5 * pixel
        + s.stroke.as_ref().map_or(0., |st| {
            let miter = if matches!(st.join, LJoin::Miter) {
                st.miter_ratio()
            } else {
                1.
            };
            0.5 * st.width.max(pixel) * miter
        });
    let extra = match s.effects.first() {
        None | Some(Effect::Grain { .. }) => 0.,
        Some(Effect::GaussianBlur { radius, pins }) if pins.is_empty() => {
            4. * radius.abs() + 2. * pixel
        }
        Some(Effect::Contour {
            steps,
            offset,
            to_center: false,
            corners: None,
            ..
        }) if matches!(s.kind, ShapeKind::Rect { .. } | ShapeKind::Ellipse { .. }) => {
            4. * f64::from(*steps) * offset.abs() + 2. * pixel
        }
        Some(Effect::Contour {
            steps,
            offset,
            to_center: false,
            corners: None,
            ..
        }) => 16. * f64::from(*steps) * offset.abs() + 2. * pixel,
        _ => return None,
    };
    let b = b.inflate(pad + extra, pad + extra);
    let b = if let Some(sh) = &s.shadow {
        if sh.perspective.is_some() || !sh.blur.is_finite() || !sh.offset.is_finite() {
            return None;
        }
        b.union(sh.bounds(b).inflate(2. * pixel, 2. * pixel))
    } else {
        b
    };
    (b.is_finite() && b.width() > 0. && b.height() > 0.).then_some(b)
}

fn linear_cast(sh: &tracedraw_core::Shadow) -> bool {
    use tracedraw_core::shadow::{FeatherDirection, FeatherEdges};
    sh.feather_direction == FeatherDirection::Middle
        && sh.feather_edges == FeatherEdges::Linear
        && (0.0..=1.5).contains(&sh.blur)
}

fn flat_cast(s: &Shape, filters: bool) -> bool {
    let Some(sh) = s.shadow else { return false };
    // The overlap grid already checks the transform, blend mode and
    // complete cast footprint. Keep isolated opacity and outlines on CPU.
    s.opacity == 1.
        && s.stroke.is_none()
        && matches!(s.fill, Fill::Solid(_))
        && s.effects.is_empty()
        && sh.perspective.is_none()
        && (0.0..=1.0).contains(&sh.opacity)
        && ((0.0..=0.4).contains(&sh.blur) || (filters && linear_cast(&sh)))
        && s.page_number.is_none()
        && s.toc.is_none()
        && s.scale_grid.is_none()
}

// Each overlay draws a second coverage mask. Folding its color into the
// base fill would give the wrong alpha on partially covered edge pixels.
fn overlay_chain(s: &Shape) -> bool {
    !s.effects.is_empty()
        && s.effects.len() <= 8
        && s.shadow.is_none()
        && s.stroke.is_none()
        && matches!(s.fill, Fill::Solid(_))
        && s.effects
            .iter()
            .all(|fx| matches!(fx, tracedraw_core::live::Effect::ColorOverlay { .. }))
}

fn candidates(shapes: &[Shape], shadows: bool, filters: bool) -> Option<Vec<bool>> {
    use std::collections::HashMap;
    let mut blocked: HashMap<(i32, i32), Vec<Rect>> = HashMap::new();
    let mut selected = vec![false; shapes.len()];
    let mut budget = 4_000_000usize;
    for (s, take) in shapes
        .iter()
        .zip(&mut selected)
        .rev()
        .filter(|(s, _)| s.visible)
    {
        let overlays = filters && overlay_chain(s);
        let mut b = if overlays {
            let mut plain = s.clone();
            plain.effects.clear();
            if !supported(&plain) {
                return None;
            }
            footprint(&plain)?
        } else {
            footprint(s)?
        };
        if filters
            && (small_gaussian(s).is_some()
                || s.shadow
                    .is_some_and(|sh| sh.blur > 0.4 && linear_cast(&sh) && flat_cast(s, true)))
        {
            // Include the kernel on both ends of the translation. A cast
            // outside a tile can still contribute samples inside the tile.
            let source = s.bounds();
            let shifted = s.shadow.map_or(source, |sh| source + sh.offset);
            let guard = 6. / MIN_MIXED_ZOOM;
            b = b.union(source.union(shifted).inflate(guard, guard));
        }
        let cell = |x: f64| (x / 8.).floor() as i32;
        let (x0, x1, y0, y1) = (cell(b.x0), cell(b.x1), cell(b.y0), cell(b.y1));
        if x1.checked_sub(x0)? > 8 || y1.checked_sub(y0)? > 8 {
            return None;
        }
        let cells = || (y0..=y1).flat_map(|y| (x0..=x1).map(move |x| (x, y)));
        let mut eligible = overlays
            || supported(s)
            || (shadows && flat_cast(s, filters))
            || (filters && small_gaussian(s).is_some());
        if eligible {
            for key in cells() {
                if let Some(list) = blocked.get(&key) {
                    budget = budget.checked_sub(list.len())?;
                    if list
                        .iter()
                        .any(|a| a.x0 <= b.x1 && a.x1 >= b.x0 && a.y0 <= b.y1 && a.y1 >= b.y0)
                    {
                        eligible = false;
                        break;
                    }
                }
            }
        }
        if eligible {
            *take = true;
        } else {
            // Also block earlier shapes below a retained neighbour.
            for key in cells() {
                budget = budget.checked_sub(1)?;
                blocked.entry(key).or_default().push(b);
            }
        }
    }
    Some(selected)
}

fn atlas_enabled(value: Option<&std::ffi::OsStr>) -> bool {
    value.map_or(cfg!(target_os = "windows"), |v| v == "1")
}

#[test]
fn atlas_default_allows_a_process_override() {
    assert_eq!(atlas_enabled(None), cfg!(target_os = "windows"));
    assert!(atlas_enabled(Some(std::ffi::OsStr::new("1"))));
    assert!(!atlas_enabled(Some(std::ffi::OsStr::new("0"))));
}

impl MapScene {
    pub fn new(doc: &Document, page: PageId) -> Option<Self> {
        // Enable standalone matrix bitmaps without moving any mixed layers.
        Self::new_with_underlay(doc, page, |_| {})
    }

    /// Publish the isolated lower layers while preparing large vector layers.
    /// The preview is provisional until the complete scene succeeds.
    pub fn new_with_underlay(
        doc: &Document,
        page: PageId,
        prepare: impl FnOnce(&mut Arc<Document>),
    ) -> Option<Self> {
        Self::while_active(doc, page, || true, prepare)
    }

    /// Stop preparing an abandoned session between batches. Camera changes
    /// alone keep the same scene alive and must not restart preparation.
    pub fn while_active(
        doc: &Document,
        page: PageId,
        active: impl Fn() -> bool + Sync,
        prepare: impl FnOnce(&mut Arc<Document>),
    ) -> Option<Self> {
        Self::build(doc, page, false, false, true, None, &active, prepare)
    }

    pub fn with_label_cache(
        doc: &Document,
        page: PageId,
        cache: &mut LabelCache,
        font_generation: Option<u64>,
        active: impl Fn() -> bool + Sync,
        prepare: impl FnOnce(&mut Arc<Document>),
    ) -> Option<Self> {
        Self::build(doc, page, false, false, true, font_generation.map(|g| (cache, g)), &active, prepare)
    }

    pub fn mixed(doc: &Document, page: PageId) -> Option<Self> {
        Self::build(doc, page, true, false, false, None, &|| true, |_| {})
    }

    pub fn mixed_shadows(doc: &Document, page: PageId) -> Option<Self> {
        Self::build(doc, page, true, true, false, None, &|| true, |_| {})
    }

    pub fn mixed_filters(doc: &Document, page: PageId) -> Option<Self> {
        Self::build(doc, page, true, true, true, None, &|| true, |_| {})
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        doc: &Document,
        page: PageId,
        mixed: bool,
        shadows: bool,
        enable_filters: bool,
        cache: Option<(&mut LabelCache, u64)>,
        active: &(dyn Fn() -> bool + Sync),
        on_underlay: impl FnOnce(&mut Arc<Document>),
    ) -> Option<Self> {
        let (page_index, p) = doc.pages.iter().enumerate().find(|(_, p)| p.id == page)?;
        // Reject a foreground master before preparing any paths. Only master
        // layers affect this decision, so no combined layer list is needed.
        let mut has_master = false;
        for layer in &doc.master {
            if layer.visible && doc.layer_shows_on(layer, page_index) {
                if layer.in_front {
                    return None;
                }
                has_master = true;
            }
        }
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
        let mut promoted = None;
        if let Some(layer) = start.checked_sub(1).filter(|_| mixed) {
            let shapes = &p.layers.get(layer)?.shapes;
            if let Some(selected) = candidates(shapes, shadows, enable_filters) {
                let mut filters = std::collections::HashMap::new();
                let mut radius = 0.0_f64;
                let mut blur = 0.0_f64;
                for (s, _) in shapes.iter().zip(&selected).filter(|(_, take)| **take) {
                    if overlay_chain(s) {
                        let evaluated = tracedraw_core::live::evaluate(s);
                        for part in std::iter::once(&evaluated.main).chain(&evaluated.above) {
                            if let Some((cmd, style)) = prepare(part, true, &mut remaining)? {
                                commands.push(cmd);
                                styles.push(style);
                            }
                        }
                        continue;
                    }
                    if let Some(r) = small_gaussian(s) {
                        let (cmd, style) = prepare(s, true, &mut remaining)??;
                        let cast = s.shadow.map(|sh| {
                            blur = blur.max(sh.blur);
                            let [red, green, blue] = sh.color.to_rgb8();
                            (
                                Transform::translate((sh.offset.x, sh.offset.y)),
                                Color::from_rgba8(
                                    red,
                                    green,
                                    blue,
                                    (sh.opacity * 255.).round() as u8,
                                ),
                            )
                        });
                        let offset = s
                            .shadow
                            .map_or(0., |sh| sh.offset.x.abs().max(sh.offset.y.abs()));
                        // The query uses twice the command width as its guard.
                        // Include the translated cast and the filter kernel.
                        let pad = offset + 6. / MIN_MIXED_ZOOM;
                        radius = radius.max(r);
                        filters.insert(commands.len(), Gaussian { radius: r, cast });
                        commands.push(Cmd::new(cmd.path().clone(), pad / 2.)?);
                        styles.push(style);
                        continue;
                    }
                    if let Some(sh) = s.shadow {
                        // A separate command lets the index find a cast even
                        // when its source lies entirely outside the view.
                        let mut cast = s.clone();
                        cast.shadow = None;
                        cast.transform = sh.silhouette_transform(s.bounds()) * s.transform;
                        cast.fill = Fill::Solid(sh.color);
                        cast.opacity = sh.opacity;
                        let (mut cmd, style) = prepare(&cast, true, &mut remaining)??;
                        if enable_filters && linear_cast(&sh) && sh.blur > 0.4 {
                            // Feathering uses half the nominal blur radius.
                            // Only the cast enters this layer, never the body.
                            let r = sh.blur / 2.;
                            radius = radius.max(r);
                            filters.insert(
                                commands.len(),
                                Gaussian {
                                    radius: r,
                                    cast: None,
                                },
                            );
                            cmd = Cmd::new(cmd.path().clone(), 3. / MIN_MIXED_ZOOM)?;
                        } else {
                            blur = blur.max(sh.blur);
                        }
                        styles.push(style);
                        commands.push(cmd);
                    }
                    if let Some((cmd, style)) =
                        prepare(s, doc.metadata.fill_open_curves, &mut remaining)?
                    {
                        styles.push(style);
                        commands.push(cmd);
                    }
                }
                if !commands.is_empty() {
                    promoted = Some(Promotion {
                        layer,
                        blur,
                        filters,
                        radius,
                        selected,
                        commands: commands.len(),
                    });
                }
            }
        }
        // A CPU-only page must fall back before copying its entire document.
        let has_matrix = || enable_filters
            && BitmapBase::split_filters(doc, page).is_some_and(|base| base.original.is_some());
        let upper = suffix.iter().filter(|l| l.visible)
            .flat_map(|l| l.shapes.iter()).filter(|s| s.visible);
        let boundary = start.checked_sub(1).and_then(|i| p.layers.get(i));
        // An isolated bitmap prefix already pays for a separate scene.
        // Its contiguous tail can join the upper layers without crossing
        // a shadow, regardless of the length of that tail.
        let isolated_prefix = start > 0 && start < p.layers.len()
            && BitmapBase::split_impl(doc, page, true, Some(start)).is_some();
        let cut = boundary
            .filter(|_| !mixed && (isolated_prefix || upper.clone().next().is_none()))
            .and_then(|l| vector_tail(&l.shapes, if isolated_prefix { 1 } else { MIN_VECTOR_TAIL }))
            .filter(|_| {
                // Other layers can reference hidden objects. Keep the complete
                // graph unless every lower layer is independent.
                isolated_prefix || p.layers.iter().take(start.saturating_sub(1)).chain(doc.master.iter())
                    .flat_map(|l| l.shapes.iter())
                    .all(independent)
            });
        if let Some(layer) = boundary.filter(|_| std::env::var_os("TRACEDRAW_EDGE_TRACE").is_some()) {
            trace_blockers(&layer.shapes, cut);
        }
        let tail = cut.and_then(|n| boundary?.shapes.get(n..)).unwrap_or_default();
        let visible_suffix = tail.iter().filter(|s| s.visible).chain(upper);
        let empty_suffix = visible_suffix.clone().next().is_none();
        if commands.is_empty() && empty_suffix && !has_matrix() {
            return None;
        }
        let underlay = start != 0 || p.background.is_some() || has_master;
        let mut overlap = false;
        active().then_some(())?;
        let mut underlay = if underlay {
            // Copy only a validated independent prefix or isolated bitmap.
            // Other layer boundaries retain the full reference graph.
            let lower = if let Some(n) = cut {
                overlap = isolated_prefix && labels::overlap(visible_suffix.clone());
                let i = start.checked_sub(1)?;
                let mut prefix = doc.clone_with_layer_prefix(page, i)?;
                let layer = prefix.page_mut(page).ok()?.layers.get_mut(i)?;
                layer.visible = true;
                layer.shapes.extend_from_slice(boundary?.shapes.get(..n)?);
                prefix
            } else if isolated_prefix {
                overlap = !mixed && labels::overlap(visible_suffix.clone());
                doc.clone_with_layer_prefix(page, start)?
            } else {
                let mut full = doc.clone();
                for layer in full.page_mut(page).ok()?.layers.get_mut(start..)? {
                    layer.visible = false;
                }
                full
            };
            Some(Arc::new(lower))
        } else {
            None
        };
        let publish = || {
            if let Some(snapshot) = underlay.as_mut() {
                on_underlay(snapshot);
            }
        };
        let mut atlas = atlas::Labels::default();
        let mut text_commands = Vec::new();
        let mut text_ids = Vec::new();
        let mut vector_ids = Vec::new();
        let glifo = atlas_enabled(std::env::var_os("TRACEDRAW_GLIFO").as_deref());
        let cache = cache.map(|(cache, generation)| {
            cache.begin(generation, glifo);
            cache
        });
        labels::with_publication(overlap, publish, || {
            let mut instances = Instances::default();
            let trace = std::env::var_os("TRACEDRAW_EDGE_TRACE").is_some();
            let started = trace.then(std::time::Instant::now);
            let unique = labels::visit(visible_suffix, cache, glifo.then_some(&mut atlas), active, |s, path| {
                if let Some((cmd, style)) = prepare_instance(
                    s, doc.metadata.fill_open_curves, &mut remaining, Some(&mut instances), path,
                )? {
                    let id = styles.len();
                    if matches!(s.kind, ShapeKind::Text { .. }) {
                        if text_ids.is_empty() {
                            vector_ids.extend(0..id);
                        }
                        text_ids.push(id);
                        text_commands.push(cmd);
                    } else {
                        if !text_ids.is_empty() {
                            vector_ids.push(id);
                        }
                        commands.push(cmd);
                    }
                    styles.push(style);
                }
                Some(())
            })?;
            if let Some(started) = started {
                let placed = styles.iter().filter(|s| s.shift != vello_extreme::kurbo::Vec2::ZERO).count();
                log::info!(target: "tracedraw::edge_trace",
                    "extreme paths elapsed_ms={} shifted={} unique_outlines={} commands={}",
                    started.elapsed().as_millis(), placed, unique + instances.0.len(), styles.len());
            }
            drop(instances);
            Some(unique)
        })?;
        active().then_some(())?;
        if styles.is_empty() && !empty_suffix && !has_matrix() {
            return None;
        }
        Some(Self {
            atlas,
            promoted,
            paper: underlay.is_none().then_some(rect),
            underlay,
            index: Index::from_shared(commands.into()),
            text: (!text_ids.is_empty()).then(|| TextLayer {
                index: Index::from_shared(text_commands.into()),
                text_ids,
                vector_ids,
            }),
            styles,
        })
    }

    /// Only an engine-certified compact translation can cross revisions.
    /// Do not hold the old engine snapshot: doing so defeats in-place Undo.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn upper_damage(doc: &Document, page: PageId, change: tracedraw_core::MoveChange) -> Option<[Rect; 2]> {
        let layers = &doc.page(page).ok()?.layers;
        let at = layers.iter().position(|l| l.id == change.layer && l.visible)?;
        let shape = layers.get(at)?.shapes.get(change.index)?;
        let [a,b,c,d,x,y] = change.before.as_coeffs();
        let [e,f,g,h,u,v] = change.after.as_coeffs();
        if [a,b,c,d] != [e,f,g,h] || !change.before.is_finite() || !change.after.is_finite()
            || shape.id != change.target || shape.transform != change.after
            || !shape.visible || !independent(shape) || shape.wrap_text || !doc.master.is_empty()
            || layers.get(at..)?.iter().filter(|l| l.visible).flat_map(|l| &l.shapes)
                .any(|s| s.visible && (!supported(s) || s.content_link.is_some() || s.live_area.is_some()))
        {
            return None;
        }
        let old = Affine::translate((x - u, y - v));
        Some([
            super::moved_reach_with(doc, &[change.target], old, old, false)?,
            super::moved_reach_with(doc, &[change.target], Affine::IDENTITY, Affine::IDENTITY, false)?,
        ])
    }

    /// The caller checks engine instance, adjacent revisions and camera identity.
    pub fn translated_underlay(
        change: tracedraw_core::MoveChange,
        after: &Document,
        page: PageId,
        lower: &Arc<Document>,
    ) -> Option<Arc<Document>> {
        let mut next = Arc::clone(lower);
        Self::refresh_underlay(change, after, page, &mut next)?;
        Some(next)
    }

    /// Check the same adjacent translation proof before mutating an exclusive
    /// prefix. Returns true for an in-place edit and false for a fresh prefix.
    pub fn refresh_underlay(
        change: tracedraw_core::MoveChange,
        after: &Document,
        page: PageId,
        lower: &mut Arc<Document>,
    ) -> Option<bool> {
        fn isolated(s: &Shape, depth: usize) -> bool {
            if depth >= 32 || s.wrap_text || s.content_link.is_some() || s.live_area.is_some()
                || s.page_number.is_some() || s.toc.is_some()
            {
                return false;
            }
            match &s.kind {
                ShapeKind::Group { children } => children.iter().all(|c| isolated(c, depth + 1)),
                _ => independent(s),
            }
        }

        let new = &after.page(page).ok()?.layers;
        let prefix = &lower.page(page).ok()?.layers;
        // A table of contents can depend on positions outside the damage.
        if lower.layers_for_page(page).ok()?.iter().any(|l| l.shapes.iter().any(|s| s.holds_toc())) {
            return None;
        }
        // The same boundary rule as build(). A pure translation preserves
        // stroke widths, but reject any support change explicitly.
        let end = new.iter().rposition(|l| {
            l.visible && l.shapes.iter().any(|s| s.visible && !supported(s))
        })? + 1;
        let upper = new.get(end..)?;
        if !upper.iter().any(|l| l.visible && l.shapes.iter().any(|s| s.visible))
            || prefix.get(end..)?.iter().any(|l| l.visible || !l.shapes.is_empty())
            || upper.iter().filter(|l| l.visible).flat_map(|l| &l.shapes).any(|s| {
                s.visible && (s.content_link.is_some() || s.live_area.is_some())
            })
        {
            return None;
        }
        let layer = new.get(..end)?.iter().position(|l| l.visible && l.id == change.layer)?;
        if layer == 0 { return None; }
        let prior = prefix.get(layer)?;
        let a = prior.shapes.get(change.index)?;
        let b = new.get(layer)?.shapes.get(change.index)?;
        if prior.id != change.layer || !prior.visible || !a.visible || !b.visible
            || a.id != change.target || b.id != a.id
            || a.transform != change.before || b.transform != change.after
            || !a.transform.is_finite() || !b.transform.is_finite()
            || a.transform.as_coeffs().get(..4) != b.transform.as_coeffs().get(..4)
            || supported(a) != supported(b) || !isolated(a, 0) || !isolated(b, 0)
        {
            return None;
        }
        // Match the prefix-only copy in build(), including nested groups.
        // Keep the bitmap visibility chosen for the current GPU size limit.
        BitmapBase::split_impl(after, page, true, Some(end))?;
        // A promoted snapshot may omit some objects. Never turn that
        // reduced representation into the worker's canonical prefix.
        let complete = prefix.get(..end)?.iter().zip(new.get(..end)?)
            .all(|(x, y)| x.id == y.id && x.shapes.len() == y.shapes.len());
        // Reconstructing a complete prefix would double-paint the GPU tail.
        // Only a validated contiguous prefix can be patched in place.
        let boundary = end.checked_sub(1)?;
        let cut = if complete {
            None
        } else {
            let n = vector_tail(&new.get(boundary)?.shapes, 1)?;
            if !prefix.get(..end)?.iter().zip(new.get(..end)?).enumerate().all(|(i,(x,y))| {
                x.id == y.id && x.shapes.len() == if i == boundary { n } else { y.shapes.len() }
                    && x.shapes.iter().zip(&y.shapes).all(|(old, next)| old.id == next.id)
            }) {
                return None;
            }
            Some(n)
        };
        if Arc::strong_count(lower) == 1 {
            let target = Arc::make_mut(lower).page_mut(page).ok()?.layers
                .get_mut(layer)?.shapes.get_mut(change.index)?;
            target.transform = change.after;
            return Some(true);
        }
        let mut next = after.clone_with_layer_prefix(page, if cut.is_some() { boundary } else { end })?;
        if let Some(n) = cut {
            let layer = next.page_mut(page).ok()?.layers.get_mut(boundary)?;
            layer.visible = true;
            layer.shapes.extend_from_slice(new.get(boundary)?.shapes.get(..n)?);
        }
        next.page_mut(page).ok()?.layers.first_mut()?.visible = prefix.first()?.visible;
        *lower = Arc::new(next);
        Some(false)
    }

    pub fn underlay(&self) -> Option<&Arc<Document>> {
        self.underlay.as_ref()
    }

    pub fn take_underlay(&mut self) -> Option<Arc<Document>> {
        self.underlay.take()
    }

    /// Small scenes do not amortize a second scene encoder. Active filters
    /// must see the complete layer, including pixels beyond a band boundary.
    pub fn allow_parallel_bands(&self, zoom: f64) -> bool {
        let active = self.promoted_count(zoom);
        let skipped = self.promoted.as_ref().map_or(0, |p| p.commands - active);
        self.styles.len().saturating_sub(skipped) >= 4096
            && (active == 0 || self.promoted.as_ref().is_none_or(|p| p.filters.is_empty()))
    }

    pub fn promoted_count(&self, zoom: f64) -> usize {
        self.promoted
            .as_ref()
            // Restore the original snapshot if a plain cast needs a blur
            // or a filter exceeds the measured one-pixel box radius.
            .filter(|p| {
                zoom >= MIN_MIXED_ZOOM
                    && (p.blur * zoom / 2.).round() == 0.
                    && (p.radius * zoom).round() <= 1.
            })
            .map_or(0, |p| p.commands)
    }

    pub fn reduced_underlay(&self, doc: &Document, page: PageId) -> Option<Arc<Document>> {
        let p = self.promoted.as_ref()?;
        let layers = &doc.page(page).ok()?.layers;
        let source = layers.get(p.layer)?;
        if source.shapes.len() != p.selected.len() {
            return None;
        }
        // Preserve hidden dependency layers when present. For an isolated
        // prefix, clone only the objects that remain on the CPU.
        if layers.get(p.layer + 1..)?.iter().all(|l| !l.visible && l.shapes.is_empty()) {
            let mut copy = doc.clone_with_layer_prefix(page, p.layer)?;
            let layer = copy.page_mut(page).ok()?.layers.get_mut(p.layer)?;
            layer.visible = source.visible;
            layer.shapes = source.shapes.iter().zip(&p.selected)
                .filter_map(|(s, selected)| (!*selected).then_some(s)).cloned().collect();
            return Some(Arc::new(copy));
        }
        let mut copy = doc.clone();
        let layer = copy.page_mut(page).ok()?.layers.get_mut(p.layer)?;
        let mut selected = p.selected.iter();
        layer
            .shapes
            .retain(|_| !selected.next().copied().unwrap_or(false));
        Some(Arc::new(copy))
    }

    /// Camera coordinates are local to each render target, including padded tiles.
    pub fn draw(&self, scene: &mut Scene, w: u16, h: u16, c: Camera) {
        self.draw_range(scene, w, h, c, self.promoted_count(c.zoom) > 0, None);
    }

    /// Original contiguous suffix, paired with the unmodified CPU underlay.
    pub fn draw_suffix(&self, scene: &mut Scene, w: u16, h: u16, c: Camera) {
        self.draw_range(scene, w, h, c, false, None);
    }

    pub fn atlas_enabled(&self) -> bool {
        self.atlas.active()
    }

    pub fn draw_atlas(&self, scene: &mut Scene, resources: &mut vello_extreme::Resources, w: u16, h: u16, c: Camera) {
        if !self.draw_range(scene, w, h, c, self.promoted_count(c.zoom) > 0, Some(resources)) {
            // A partially recorded run cannot be overpainted without changing alpha.
            scene.reset();
            self.draw(scene, w, h, c);
        }
    }

    fn draw_range(&self, scene: &mut Scene, w: u16, h: u16, c: Camera, mixed: bool,
                  mut resources: Option<&mut vello_extreme::Resources>) -> bool {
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
        let screen = Transform::new([z, 0., 0., -z, c.x, c.y]);
        scene.set_transform(screen);
        // Two pixels for the largest miter of a device hairline, plus AA.
        let view = Bounds::new(
            (-c.x - 4.) / z,
            (c.y - f64::from(h) - 4.) / z,
            (f64::from(w) - c.x + 4.) / z,
            (c.y + 4.) / z,
        );
        let first = self
            .promoted
            .as_ref()
            .filter(|_| !mixed)
            .map_or(0, |p| p.commands);
        let mut placements = PlacementRun::default();
        let trace = std::env::var_os("TRACEDRAW_EDGE_DRAW").is_some();
        let mut labels = 0usize;
        let mut label_us = 0u128;
        let mut run_start = None;
        for (id, index, local) in ordered_candidates(&self.index, self.text.as_ref(), view, first) {
            let (Some(cmd), Some(style)) = (index.commands().get(local), self.styles.get(id))
            else {
                continue;
            };
            let pad = 2. * cmd.stroke_width();
            let b = cmd.bounds().inflate(pad, pad);
            if b.x1 < view.x0 || b.x0 > view.x1 || b.y1 < view.y0 || b.y0 > view.y1 {
                continue;
            }
            let filter = self
                .promoted
                .as_ref()
                .filter(|p| id < p.commands && !p.filters.is_empty())
                .and_then(|p| p.filters.get(&id));
            if let Some(f) = filter {
                if !effect_visible(cmd.bounds(), f.cast.map(|(offset, _)| offset), view) {
                    continue;
                }
            }
            if filter.is_none() && style.pen.is_none()
                && style.shift != vello_extreme::kurbo::Vec2::ZERO
            {
                if trace {
                    labels += 1;
                    run_start.get_or_insert_with(std::time::Instant::now);
                }
                if placements.set(style.paint, style.rule) {
                    scene.set_paint(style.paint);
                    scene.set_fill_rule(style.rule);
                }
                let at = screen * Transform::translate(style.shift);
                if let Some(res) = resources.as_deref_mut() {
                    if let Some(run) = self.atlas.get(cmd) {
                        if !run.draw(scene, res, at) {
                            return false;
                        }
                        scene.set_paint(style.paint);
                        scene.set_fill_rule(style.rule);
                        continue;
                    }
                }
                scene.set_transform(at);
                scene.fill_path(cmd.path());
                continue;
            }
            if placements.finish() {
                scene.set_transform(screen);
                if let Some(t) = run_start.take() {
                    label_us += t.elapsed().as_micros();
                }
            }
            if let Some(filter) = filter {
                // Three discrete box passes have variance r * (r + 1).
                // Filter the composited silhouette and body together.
                let r = (filter.radius * z).round();
                let pushed = r > 0.
                    && vello_extreme::push_gaussian(scene, ((r * (r + 1.)).sqrt() / z) as f32);
                scene.set_fill_rule(style.rule);
                if let Some((offset, color)) = filter.cast {
                    scene.set_transform(screen * offset);
                    scene.set_paint(color);
                    scene.fill_path(cmd.path());
                    scene.set_transform(screen);
                }
                scene.set_paint(style.paint);
                scene.fill_path(cmd.path());
                if pushed {
                    scene.pop_layer();
                }
                continue;
            }
            scene.set_paint(style.paint);
            if let Some(pen) = &style.pen {
                let mut stroke = pen.clone();
                if style.hairline || stroke.width * z < 1. {
                    stroke.width = 1. / z;
                }
                let extent = 4. * stroke.width;
                scene.set_stroke(stroke);
                if let Some((ink, behind, opacity)) = style.pair {
                    // Isolate the pair so overlapping paint gets opacity once.
                    if opacity < 1. {
                        scene.push_opacity_layer(opacity);
                    }
                    scene.set_fill_rule(style.rule);
                    if !behind {
                        scene.fill_path(cmd.path());
                    }
                    scene.set_paint(ink);
                    scene.stroke_path(cmd.path());
                    if behind {
                        scene.set_paint(style.paint);
                        scene.fill_path(cmd.path());
                    }
                    if opacity < 1. {
                        scene.pop_layer();
                    }
                } else if cmd.path().elements().len() >= 1000 {
                    // The index only trims a single open subpath. Keep full
                    // segments and room for the widest allowed join and AA.
                    let visible = view.inflate(extent, extent);
                    // Choose the same page-space level before clipping each tile.
                    let source = if style.round_road {
                        index.road_path(local, z).unwrap_or_else(|| cmd.path())
                    } else if style.thin_road {
                        index.thin_road_path(local, z).unwrap_or_else(|| cmd.path())
                    } else {
                        cmd.path()
                    };
                    let clipped = index.clip(local, source, visible);
                    let path = clipped.as_ref().unwrap_or(source);
                    if !path.elements().is_empty() {
                        scene.stroke_path(path);
                    }
                } else {
                    scene.stroke_path(cmd.path());
                }
            } else {
                scene.set_fill_rule(style.rule);
                scene.fill_path(cmd.path());
            }
        }
        if placements.finish() {
            scene.set_transform(screen);
        }
        if trace {
            if let Some(t) = run_start {
                label_us += t.elapsed().as_micros();
            }
            log::info!(target: "tracedraw::edge_trace",
                "extreme placement runs zoom={z} height={h} labels={labels} elapsed_us={label_us}");
        }
        true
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
    fn upper_move_damage_excludes_the_empty_corridor() {
        let mut doc = Document::new("map", Size::new(500., 80.));
        doc.master.clear();
        let mut shape = square(201, 30);
        shape.transform = Affine::translate((300., 0.));
        let page = doc.pages[0].id;
        let mut layer = Layer::new(doc.ids_mut().layer(), "Road");
        let change = tracedraw_core::MoveChange {
            revision: 1, target: shape.id, layer: layer.id, index: 0,
            before: Affine::IDENTITY, after: shape.transform,
        };
        layer.shapes.push(shape);
        doc.pages[0].layers.push(layer);
        let [a, b] = MapScene::upper_damage(&doc, page, change).unwrap();
        assert!(a.x1 < 150. && b.x0 > 150.);
        assert!(a.contains((5., 5.)) && b.contains((305., 5.)));
    }

    #[test]
    fn road_detail_requires_round_joins_caps_and_no_fill() {
        let mut s = square(1, 20);
        let mut pen = Stroke::new(Ink::BLACK, 0.2);
        pen.join = LJoin::Round;
        pen.cap = LCap::Round;
        s.stroke = Some(pen);
        let eligible = |s: &Shape| prepare(s, true, &mut 128).unwrap().unwrap().1.round_road;
        assert!(!eligible(&s));
        s.fill = Fill::None;
        assert!(eligible(&s));
        s.stroke.as_mut().unwrap().cap = LCap::Butt;
        assert!(!eligible(&s));
        assert!(!prepare(&s, true, &mut 128).unwrap().unwrap().1.thin_road);
        s.stroke.as_mut().unwrap().join = LJoin::Miter;
        assert!(prepare(&s, true, &mut 128).unwrap().unwrap().1.thin_road);
    }

    #[test]
    fn road_blocks_keep_visible_segments_and_protect_closed_paths() {
        let mut road = BezPath::new();
        road.move_to((0., 1.));
        for x in 1..5000 {
            road.line_to((x as f64, 1.));
        }
        let mut closed = road.clone();
        closed.close_path();
        let index = Index::from_shared(vec![
            Cmd::new(road, 1.).unwrap(),
            Cmd::new(closed, 1.).unwrap(),
        ].into());
        let view = Bounds::new(2000., 0., 2100., 10.).inflate(4., 4.);
        let clipped = index.clip(0, index.commands()[0].path(), view).unwrap();
        assert!(clipped.elements().len() < 256);
        assert!(clipped.control_box().x0 < view.x0 && clipped.control_box().x1 > view.x1);
        assert!(index.clip(1, index.commands()[1].path(), view).is_none());
    }

    #[test]
    fn placement_state_ends_at_each_non_label_boundary() {
        let mut run = PlacementRun::default();
        let ink = Color::from_rgba8(1, 2, 3, 128);
        assert!(!run.finish());
        assert!(run.set(ink, Rule::NonZero));
        assert!(!run.set(ink, Rule::NonZero));
        assert!(run.set(ink, Rule::EvenOdd));
        assert!(run.set(Color::from_rgba8(1, 2, 3, 129), Rule::EvenOdd));
        assert!(run.finish());
        assert!(!run.finish());
        assert!(run.set(ink, Rule::NonZero));
    }

    #[test]
    fn independent_label_queries_keep_translucent_paint_order() {
        use vello_extreme::kurbo::Shape as _;
        let shape = |x: f64| Cmd::new(Bounds::new(x, 0., x + 1., 1.).to_path(0.1), 0.).unwrap();
        let vectors = Index::from_shared(vec![shape(0.), shape(2.), shape(4.)].into());
        let labels = TextLayer {
            index: Index::from_shared(vec![shape(1.), shape(3.)].into()),
            text_ids: vec![1, 3],
            vector_ids: vec![0, 2, 4],
        };
        let view = Bounds::new(-1., -1., 6., 2.);
        let ids = |first| ordered_candidates(&vectors, Some(&labels), view, first)
            .map(|(id, _, local)| (id, local)).collect::<Vec<_>>();
        assert_eq!(ids(0), [(0, 0), (1, 0), (2, 1), (3, 1), (4, 2)]);
        assert_eq!(ids(1), [(1, 0), (2, 1), (3, 1), (4, 2)]);
        assert_eq!(ordered_candidates(&vectors, None, view, 1).count(), 2);
    }

    #[test]
    fn shared_labels_keep_one_path_and_distinct_index_bounds() {
        use vello_extreme::kurbo::Vec2;
        let mut path = BezPath::new();
        path.move_to((1., 2.));
        path.line_to((4., 5.));
        let path = Arc::new(path);
        let mut cache = Instances::default();
        let a = cache.place(path.clone(), Vec2::new(10., 30.)).unwrap();
        let b = cache.place(path.clone(), Vec2::new(100., 300.)).unwrap();
        assert!(std::ptr::eq(a.path(), b.path()));
        assert_eq!(a.bounds(), Bounds::new(11., 32., 14., 35.));
        assert_eq!(cache.0.len(), 1);
        assert!(cache.place(path, Vec2::new(f64::NAN, 0.)).is_none());
        let index = Index::from_shared(vec![a,b].into());
        assert_eq!(index.query(Bounds::new(101., 302., 104., 305.)), vec![1]);
    }

    #[test]
    fn ellipse_subdivision_preserves_endpoints_and_counts_segments() {
        let mut s = square(1, 70);
        s.kind = ShapeKind::Ellipse {
            rect: Rect::new(1., 2., 4., 6.),
            arc: None,
        };
        let original = s.page_path();
        let mut budget = 512;
        let path = page_geometry(&s, &mut budget).unwrap();
        let mut ends = path.elements().iter().filter_map(|el| match el {
            vello_extreme::kurbo::PathEl::CurveTo(_, _, p) => Some(*p),
            _ => None,
        });
        for el in original.elements() {
            if let PathEl::CurveTo(_, _, p) = el {
                let end = ends.nth(3).unwrap();
                assert!((end.x - p.x).abs() < 1e-12 && (end.y - p.y).abs() < 1e-12);
            }
        }
        assert!(ends.next().is_none());
        assert_eq!(budget + path.elements().len(), 512);
        assert!(page_geometry(&s, &mut (path.elements().len() - 1)).is_none());
    }

    #[test]
    fn matrix_bitmap_uses_original_only_at_native_resolution() {
        use tracedraw_core::{BitmapEffect, BitmapFxStack};
        let png = |r: u8| {
            let mut bytes = Vec::new();
            let mut encoder = png::Encoder::new(&mut bytes, 2, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[r, 0, 0, 255].repeat(4))
                .unwrap();
            tracedraw_core::SharedBytes::from(bytes)
        };
        let mut doc = Document::new("mapped", Size::new(2., 2.));
        let page = doc.pages[0].id;
        let rect = doc.pages[0].rect();
        let mut fx = BitmapEffect {
            id: "channel_mixer".into(),
            params: Default::default(),
            visible: true,
        };
        fx.params.insert("red_red".into(), 50.);
        let mut hidden = fx.clone();
        hidden.visible = false;
        hidden.id = "noise".into();
        let mut shape = Shape::new(
            ShapeId(100),
            ShapeKind::Bitmap {
                rect,
                width_px: 2,
                height_px: 2,
                png: png(50),
                fx: Some(Box::new(BitmapFxStack {
                    rect,
                    width_px: 2,
                    height_px: 2,
                    png: png(100),
                    effects: vec![hidden, fx],
                })),
            },
        );
        shape.stroke = None;
        doc.pages[0].layers[0].shapes.push(shape);
        assert!(BitmapBase::split(&doc, page).is_none());
        let base = BitmapBase::split_filters(&doc, page).unwrap();
        assert!(MapScene::new(&doc, page).unwrap().underlay().is_some());
        let mut preview = None;
        let scene = MapScene::new_with_underlay(&doc, page, |snapshot| {
            assert!(preview.is_none());
            base.set_cpu_bitmap(snapshot, false).unwrap();
            preview = Some(Arc::clone(snapshot));
        }).unwrap();
        assert!(Arc::ptr_eq(scene.underlay().unwrap(), &preview.unwrap()));
        assert!(!scene.underlay().unwrap().pages[0].layers[0].visible);
        assert!(doc.pages[0].layers[0].visible);
        assert!(MapScene::mixed_filters(&doc, page)
            .unwrap()
            .underlay()
            .is_some());
        assert_eq!(base.matrices(0).unwrap()[0].0[0][0], 0.5);
        assert_eq!(base.pixels(0, false).unwrap().data()[0], 100);
        assert!(base.matrices(1).is_none());
        assert_eq!(base.pixels(1, false).unwrap().data()[0], 50);
        let mut top = Layer::new(doc.ids_mut().layer(), "vectors");
        top.shapes.push(square(101, 20));
        doc.pages[0].layers.push(top);
        let with_vectors = MapScene::new_with_underlay(&doc, page, |lower| {
            assert!(lower.pages[0].layers[1].shapes.is_empty());
            assert!(!lower.pages[0].layers[1].visible);
        }).unwrap();
        assert_eq!(with_vectors.styles.len(), 1);
        assert_eq!(doc.pages[0].layers[1].shapes.len(), 1);
        // A translucent vector above the last shadow must precede the
        // existing upper layer and disappear from the CPU snapshot.
        let mut layered = doc.clone();
        let mut marks = Layer::new(layered.ids_mut().layer(), "marks");
        let mut shadow = square(110, 30);
        shadow.shadow = Some(Default::default());
        marks.shapes.extend([shadow, square(111, 40)]);
        layered.pages[0].layers.insert(1, marks);
        let scene = MapScene::new(&layered, page).unwrap();
        let base_layer = &scene.underlay().unwrap().pages[0].layers[1];
        assert_eq!(base_layer.shapes.len(), 1);
        assert!(base_layer.shapes[0].shadow.is_some());
        assert_eq!(scene.styles.len(), 2);
        assert_eq!(scene.styles[0].paint, Color::from_rgba8(40, 20, 50, 128));
        assert_eq!(scene.styles[1].paint, Color::from_rgba8(20, 20, 50, 128));
        let mut middle = Layer::new(doc.ids_mut().layer(), "group");
        middle.shapes.push(Shape::new(ShapeId(102), ShapeKind::Group {
            children: vec![square(103, 40), square(104, 90)],
        }));
        doc.pages[0].layers.insert(1, middle);
        let split = MapScene::new(&doc, page).unwrap();
        let lower = split.underlay().unwrap();
        assert_eq!(lower.pages[0].layers[1], doc.pages[0].layers[1]);
        assert!(lower.pages[0].layers[2].shapes.is_empty());
        assert_eq!(doc.pages[0].layers[2].shapes.len(), 1);
        assert!(BitmapBase::split_filters(lower, page).is_none());
        let mut moved = doc.clone();
        moved.pages[0].layers[1].shapes[0].transform = Affine::translate((0.1, 0.));
        let change = tracedraw_core::MoveChange {
            revision: 1, target: ShapeId(102), layer: moved.pages[0].layers[1].id, index: 0,
            before: Affine::IDENTITY, after: Affine::translate((0.1, 0.)),
        };
        let (layer, _) = crate::compact_move_bounds(lower, &moved, page, change).unwrap();
        assert_eq!(layer, 1);
        assert!(crate::compact_move_bounds(&moved, &moved, page, change).is_none());
        let refreshed = MapScene::translated_underlay(change, &moved, page, lower).unwrap();
        let mut owned = Arc::new((**lower).clone());
        let shapes = owned.pages[0].layers[1].shapes.as_ptr();
        let old = Arc::downgrade(&owned);
        assert_eq!(MapScene::refresh_underlay(change, &moved, page, &mut owned), Some(true));
        assert!(old.upgrade().is_none());
        assert_eq!(owned.pages[0].layers[1].shapes.as_ptr(), shapes);
        assert_eq!(owned, refreshed);
        assert_eq!(refreshed.pages[0].layers[1], moved.pages[0].layers[1]);
        assert!(refreshed.pages[0].layers[2].shapes.is_empty());
        let inverse = tracedraw_core::MoveChange { before: change.after, after: change.before, ..change };
        assert_eq!(MapScene::translated_underlay(inverse, &doc, page, &refreshed).as_ref(), Some(lower));
        assert!(MapScene::translated_underlay(inverse, &moved, page, lower).is_none());
        moved.pages[0].layers[1].shapes[0].wrap_text = true;
        assert!(MapScene::translated_underlay(change, &moved, page, lower).is_none());
        doc.pages[0].layers[1].shapes[0].overprint_fill = true;
        let full = MapScene::new(&doc, page).unwrap();
        let hidden = &full.underlay().unwrap().pages[0].layers[2];
        assert!(!hidden.visible);
        assert_eq!(hidden.shapes.len(), 1);
        doc.pages[0].layers.remove(1);
        doc.pages[0].layers.pop();
        if let ShapeKind::Bitmap {
            fx: Some(stack), ..
        } = &mut doc.pages[0].layers[0].shapes[0].kind
        {
            stack.effects[0].visible = true;
        }
        assert!(BitmapBase::split_filters(&doc, page).is_none());
    }

    #[test]
    fn bitmap_budget_and_compositing_boundaries() {
        let base = BitmapBase {
            original: None,
            size: (12000, 12000),
            rect: Rect::new(0., 0., 1200., 1200.),
            png: Vec::<u8>::new().into(),
            page: PageId(1),
        };
        assert_eq!(base.level(1.489, 4096), Some(2));
        assert_eq!(base.level(0.7, 4096), Some(3));
        assert_eq!(base.level(1.489, 2048), None);
        assert_eq!(base.level(4., 16384), None);
        let mut shape = square(7, 80);
        shape.shadow = Some(tracedraw_core::Shadow::default());
        assert!(independent(&shape));
        shape.shadow.as_mut().unwrap().color = Ink::rgb8(16, 24, 32);
        assert!(!independent(&shape));
        shape.shadow.as_mut().unwrap().merge = tracedraw_core::live::MergeMode::Normal;
        assert!(independent(&shape));
        shape.overprint_fill = true;
        assert!(!independent(&shape));
    }

    #[test]
    fn only_visible_applicable_master_layers_affect_scene_preparation() {
        let mut doc = Document::new("masters", Size::new(40., 40.));
        let page = doc.pages[0].id;
        doc.pages[0].layers[0].shapes.push(square(41, 20));
        let mut master = Layer::new(doc.ids_mut().layer(), "master");
        master.shapes.push(square(42, 30));
        master.in_front = true;
        master.scope = tracedraw_core::MasterScope::Even;
        doc.master.push(master);
        assert!(MapScene::new(&doc, page).unwrap().underlay().is_none());
        let master = doc.master.last_mut().unwrap();
        master.scope = tracedraw_core::MasterScope::Odd;
        master.visible = false;
        assert!(MapScene::new(&doc, page).unwrap().underlay().is_none());
        doc.master.last_mut().unwrap().visible = true;
        assert!(MapScene::new(&doc, page).is_none());
        doc.master.last_mut().unwrap().in_front = false;
        assert!(MapScene::new(&doc, page).unwrap().underlay().is_some());
    }

    #[test]
    fn prefix_snapshot_matches_removing_only_the_selected_suffix() {
        let mut doc = Document::new("layers", Size::new(40., 40.));
        let id = doc.pages[0].id;
        doc.pages[0].layers[0].shapes.push(square(41, 20));
        let mut upper = Layer::new(doc.ids_mut().layer(), "upper");
        upper.locked = true;
        upper.printable = false;
        upper.shapes.push(square(42, 30));
        doc.pages[0].layers.push(upper);
        let mut other = doc.pages[0].clone();
        other.id = doc.ids_mut().page();
        doc.pages.insert(0, other);
        doc.data.push(("source".into(), "original".into()));
        assert!(doc.clone_with_layer_prefix(id, 3).is_none());
        assert!(doc.clone_with_layer_prefix(PageId(u64::MAX), 0).is_none());
        for end in 0..=2 {
            let mut expected = doc.clone();
            for layer in &mut expected.page_mut(id).unwrap().layers[end..] {
                layer.visible = false;
                layer.shapes.clear();
            }
            assert_eq!(doc.clone_with_layer_prefix(id, end).unwrap(), expected);
        }
    }

    #[test]
    fn placed_outlines_keep_page_width_and_hairline_semantics() {
        let mut s = square(1, 20);
        let mut pen = Stroke::new(Ink::BLACK, 0.5);
        pen.scale_with_object = true;
        s.stroke = Some(pen.clone());
        s.transform = Affine::translate((100., -50.));
        assert!(supported(&s));
        let (cmd, _) = prepare(&s, true, &mut 128).unwrap().unwrap();
        assert_eq!(cmd.bounds(), Bounds::new(102., -48., 112., -38.));
        assert_eq!(cmd.stroke_width(), 0.5);
        s.transform *= Affine::rotate(0.3) * Affine::scale(3.);
        assert!(supported(&s));
        assert!((page_width(s.transform, &pen).unwrap() - 1.5).abs() < 1e-12);
        pen.scale_with_object = false;
        assert_eq!(page_width(s.transform, &pen), Some(0.5));
        pen.scale_with_object = true;
        pen.width = Stroke::HAIRLINE;
        assert_eq!(page_width(s.transform, &pen), Some(Stroke::HAIRLINE));
        s.transform = Affine::scale(0.001);
        assert!(!prepare(&s, true, &mut 128).unwrap().unwrap().1.hairline);
        for t in [Affine::scale_non_uniform(1., 2.), Affine::scale(0.),
            Affine::new([1., 0., 0.1, 1., 0., 0.])] {
            s.transform = t;
            assert!(!supported(&s));
        }
    }

    #[test]
    fn large_tail_keeps_overlapping_shadow_below_vectors_once() {
        let mut doc = Document::new("map", Size::new(40., 40.));
        let id = doc.pages[0].id;
        let shapes = &mut doc.pages[0].layers[0].shapes;
        shapes.push(square(1, 10));
        let mut blocker = square(2, 20);
        blocker.shadow = Some(Default::default());
        shapes.push(blocker);
        shapes.extend((0..MIN_VECTOR_TAIL).map(|i| square(i as u64 + 3, 30)));
        let scene = MapScene::new(&doc, id).unwrap();
        let lower = scene.underlay().unwrap();
        assert!(lower.pages[0].layers[0].visible);
        assert_eq!(lower.pages[0].layers[0].shapes.len(), 2);
        assert!(lower.pages[0].layers[0].shapes[1].shadow.is_some());
        assert_eq!(scene.styles.len(), MIN_VECTOR_TAIL);
        assert_eq!(doc.pages[0].layers[0].shapes.len(), MIN_VECTOR_TAIL + 2);
        let mut dependent = Layer::new(doc.ids_mut().layer(), "lower");
        let mut overprint = square(998, 40);
        overprint.overprint_fill = true;
        dependent.shapes.push(overprint);
        doc.pages[0].layers.insert(0, dependent);
        assert!(MapScene::new(&doc, id).is_none());
        doc.pages[0].layers.remove(0);
        doc.pages[0].layers[0].shapes.push(square(999, 40));
        doc.pages[0].layers[0].shapes.last_mut().unwrap().shadow = Some(Default::default());
        assert!(MapScene::new(&doc, id).is_none());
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
        assert!(!split.allow_parallel_bands(1.));
        let lower = split.underlay().unwrap();
        assert!(lower.pages[0].layers[0].visible);
        assert!(!lower.pages[0].layers[1].visible);
        // Without isolation, hidden shapes can be dependencies of lower layers.
        assert_eq!(lower.pages[0].layers[1].shapes, doc.pages[0].layers[1].shapes);
        assert!(doc.pages[0].layers[1].visible);
        doc.pages[0].layers[1].shapes[0].stroke = Some(Stroke::default());
        let paired = MapScene::new(&doc, id).unwrap();
        let (_, behind, opacity) = paired.styles[0].pair.unwrap();
        assert!(!behind);
        assert_eq!(opacity, 0.5);
        doc.pages[0].layers[1].shapes[0]
            .stroke
            .as_mut()
            .unwrap()
            .behind_fill = true;
        assert!(MapScene::new(&doc, id).unwrap().styles[0].pair.unwrap().1);
        doc.pages[0].layers[1].shapes[0]
            .stroke
            .as_mut()
            .unwrap()
            .dash = vec![1., 1.];
        assert!(MapScene::new(&doc, id).is_none());
    }

    #[test]
    fn overlay_chain_preserves_painter_order_and_opacity() {
        let mut doc = Document::new("overlay", Size::new(80., 40.));
        let id = doc.pages[0].id;
        let mut shape = square(1, 100);
        for red in [170, 240] {
            shape
                .effects
                .push(tracedraw_core::live::Effect::ColorOverlay {
                    color: Ink::rgb8(red, 0, 0),
                    opacity: 0.5,
                });
        }
        doc.pages[0].layers[0].shapes.push(shape);
        let scene = MapScene::mixed_filters(&doc, id).unwrap();
        assert_eq!(scene.promoted_count(1.5), 3);
        assert_eq!(scene.styles[1].paint, Color::from_rgba8(170, 0, 0, 64));
        assert_eq!(scene.styles[2].paint, Color::from_rgba8(240, 0, 0, 64));
    }

    #[test]
    fn soft_cast_filters_only_linear_middle_feathering() {
        let mut doc = Document::new("cast", Size::new(80., 40.));
        let id = doc.pages[0].id;
        let mut s = square(1, 100);
        s.opacity = 1.;
        s.shadow = Some(Default::default());
        doc.pages[0].layers[0].shapes.push(s);
        let scene = MapScene::mixed_filters(&doc, id).unwrap();
        assert_eq!(scene.promoted_count(1.5), 2);
        assert_eq!(scene.promoted_count(2.), 0);
        let filters = &scene.promoted.as_ref().unwrap().filters;
        assert_eq!(filters.len(), 1);
        assert_eq!(filters.get(&0).unwrap().radius, 0.75);
        doc.pages[0].layers[0].shapes[0]
            .shadow
            .as_mut()
            .unwrap()
            .feather_direction = tracedraw_core::shadow::FeatherDirection::Outside;
        assert!(MapScene::mixed_filters(&doc, id).is_none());
    }

    #[test]
    fn gaussian_scope_keeps_body_and_cast_together() {
        let mut doc = Document::new("filter", Size::new(80., 40.));
        let id = doc.pages[0].id;
        let mut s = square(1, 100);
        s.opacity = 1.;
        s.shadow = Some(tracedraw_core::Shadow {
            blur: 0.2,
            ..Default::default()
        });
        s.effects.push(tracedraw_core::live::Effect::GaussianBlur {
            radius: 0.4,
            pins: Vec::new(),
        });
        doc.pages[0].layers[0].shapes.push(s);
        let scene = MapScene::mixed_filters(&doc, id).unwrap();
        assert_eq!(scene.promoted_count(2.), 1);
        assert_eq!(scene.promoted_count(4.), 0);
        let mut target = Scene::new(160, 80);
        scene.draw(
            &mut target,
            160,
            80,
            Camera {
                zoom: 2.,
                x: 0.,
                y: 60.,
            },
        );
        assert!(scene
            .reduced_underlay(scene.underlay().unwrap(), id)
            .unwrap()
            .pages[0]
            .layers[0]
            .shapes
            .is_empty());
    }

    #[test]
    fn flat_cast_switches_back_before_first_blur_pass() {
        let mut doc = Document::new("casts", Size::new(120., 40.));
        let id = doc.pages[0].id;
        let mut s = square(1, 80);
        s.opacity = 1.;
        s.shadow = Some(tracedraw_core::Shadow {
            blur: 0.25,
            ..Default::default()
        });
        doc.pages[0].layers[0].shapes.push(s);
        let scene = MapScene::mixed_shadows(&doc, id).unwrap();
        assert_eq!(scene.promoted_count(3.999), 2);
        assert_eq!(scene.promoted_count(4.), 0);
        assert_eq!(scene.promoted_count(1.), 0);
        assert_eq!(scene.underlay().unwrap().pages[0].layers[0].shapes.len(), 1);
    }

    #[test]
    fn mixed_order_keeps_transitive_overlaps_and_reverts_for_small_scales() {
        let mut doc = Document::new("map", Size::new(120., 40.));
        let id = doc.pages[0].id;
        let mut shapes = Vec::new();
        for (i, x) in [0., 9., 18., 60.].into_iter().enumerate() {
            let mut s = square(i as u64 + 1, 80);
            if let ShapeKind::Rect { rect, .. } = &mut s.kind {
                rect.x0 += x;
                rect.x1 += x;
            }
            if i == 2 {
                s.shadow = Some(Default::default());
            }
            shapes.push(s);
        }
        doc.pages[0].layers[0].shapes = shapes;
        let mixed = MapScene::mixed(&doc, id).unwrap();
        assert_eq!(mixed.promoted_count(1.5), 1);
        assert_eq!(mixed.promoted_count(0.7), 0);
        let lower = mixed.underlay().unwrap();
        let reduced = mixed.reduced_underlay(lower, id).unwrap();
        assert_eq!(lower.pages[0].layers[0].shapes.len(), 4);
        assert_eq!(
            reduced.pages[0].layers[0]
                .shapes
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![ShapeId(1), ShapeId(2), ShapeId(3)]
        );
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
        assert!(split.allow_parallel_bands(1.489));
        let base = BitmapBase::split(lower, page.id).unwrap();
        assert_eq!(base.level(1.489, 4096), Some(2));
        assert!(lower.pages[0].layers[0].visible);
        let mut overlay = lower.clone();
        base.set_cpu_bitmap(&mut overlay, false).unwrap();
        assert!(!overlay.pages[0].layers[0].visible);
        assert!(overlay.pages[0].layers[1].visible);
        assert!(lower.pages[0].layers[0].visible);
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
