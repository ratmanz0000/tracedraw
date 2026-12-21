//! Immutable, ordered drag preview planes. Discard them on camera or document changes.
use super::*;
use std::sync::atomic::AtomicBool;
use tracedraw_core::live::MergeMode;

/// All three surfaces use the same device coordinates and premultiplied RGBA.
pub struct MovePlanes {
    pub base: Pixmap,
    pub moved: Pixmap,
    pub upper: Option<Pixmap>,
}

fn independent(shape: &Shape, depth: usize, stationary: bool, cancel: &AtomicBool) -> bool {
    use tracedraw_core::live::Effect;
    if is_cancelled(Some(cancel)) {
        return false;
    }
    if !shape.visible {
        return true;
    }
    // The static overlay keeps its page coordinates. Its contour, unpinned
    // blur and grain read only the object's own pixels or geometry. Unknown
    // contour reach can put even distant objects in every candidate list.
    let local = match shape.effects.as_slice() {
        [] => true,
        [Effect::Contour { steps: 1..=8, to_center: false, .. }]
        | [Effect::Grain { .. }] => stationary,
        [Effect::GaussianBlur { radius, pins }] => {
            stationary && radius.is_finite() && pins.is_empty()
        }
        _ => false,
    };
    if depth >= 64
        || shape.wrap_text
        || !local
        || shape.overprint_fill
        || shape.overprint_outline
        || shape.opacity_mask.is_some()
        || shape.group_look.is_some()
        || shape.fill_looks.is_some()
        || shape.content_link.is_some()
        || shape.live_area.is_some()
    {
        return false;
    }
    if let Some(shadow) = &shape.shadow {
        // Multiplication by black contributes zero source RGB on every
        // backdrop, exactly as a black source-over coverage mask does.
        if shadow.merge != MergeMode::Normal
            && !(shadow.merge == MergeMode::Multiply && shadow.color.to_rgb8() == [0; 3])
        {
            return false;
        }
    }
    match &shape.kind {
        ShapeKind::Group { children } => children.iter().all(|s| independent(s, depth + 1, stationary, cancel)),
        ShapeKind::ClipFrame { frame, contents } => {
            independent(frame, depth + 1, stationary, cancel) && contents.iter().all(|s| independent(s, depth + 1, stationary, cancel))
        }
        ShapeKind::Table(_) | ShapeKind::SymbolInstance { .. } => false,
        _ => true,
    }
}

/// Prepare a single contiguous run of visible top-level objects. Call on
/// the render worker only. A rejected split needs ordinary scene rendering.
pub fn render_move_planes(
    doc: &Document,
    page: PageId,
    opts: &RenderOptions,
    ids: &[ShapeId],
    cancel: &AtomicBool,
) -> Option<MovePlanes> {
    render_drag(doc, page, opts, ids, cancel, false, DragSource::Borrowed, None)
}

/// The stationary images retain viewport size. The moving image may have
/// equal margins on all four sides, measured in whole device pixels.
pub fn render_move_planes_with_margin(
    doc: &Document,
    page: PageId,
    opts: &RenderOptions,
    ids: &[ShapeId],
    cancel: &AtomicBool,
) -> Option<MovePlanes> {
    render_drag(doc, page, opts, ids, cancel, true, DragSource::Borrowed, None)
}

/// Consume the worker's snapshot. On large, sparsely visible pages release
/// it after culling, before expensive raster work can overlap the edit.
pub fn render_move_snapshot(
    source: std::sync::Arc<Document>,
    page: PageId,
    opts: &RenderOptions,
    ids: &[ShapeId],
    cancel: &AtomicBool,
) -> Option<MovePlanes> {
    render_move_snapshot_prepared(source, page, opts, ids, cancel, None)
}

/// Use only already prepared geometry for this exact immutable page.
/// A pending pan or another view must never stall a drag.
pub fn render_move_snapshot_prepared(
    source: std::sync::Arc<Document>,
    page: PageId,
    opts: &RenderOptions,
    ids: &[ShapeId],
    cancel: &AtomicBool,
    prepared: Option<std::sync::Arc<ProgressivePage>>,
) -> Option<MovePlanes> {
    let cached = prepared.filter(|p| p.matches(&source, page)
        && p.stable_pan.is_none() && p.bounds.get().is_some()
        && p.paint_layers.layers.get().is_some());
    render_drag(source, page, opts, ids, cancel, true, DragSource::Worker(cached), None)
}

/// Like the full snapshot, with a device origin for an interior moving plane.
/// A zero origin retains the existing symmetric margin convention.
pub fn render_move_snapshot_cropped(
    source: std::sync::Arc<Document>, page: PageId, opts: &RenderOptions,
    ids: &[ShapeId], cancel: &AtomicBool, prepared: Option<std::sync::Arc<ProgressivePage>>,
) -> Option<(MovePlanes, [usize; 2])> {
    let cached = prepared.filter(|p| p.matches(&source, page)
        && p.stable_pan.is_none() && p.bounds.get().is_some()
        && p.paint_layers.layers.get().is_some());
    let mut offset = [0; 2];
    let planes = render_drag(source, page, opts, ids, cancel, true, DragSource::Worker(cached), Some(&mut offset))?;
    Some((planes, offset))
}

fn interior_drag(middle: &[&Shape], boxes: &PageBounds, opts: &RenderOptions) -> Option<(RenderOptions, [usize; 2])> {
    let mut bounds: Option<Rect> = None;
    for s in middle {
        if !local_primitive(s, 0) { return None; }
        let r = if matches!(s.kind, ShapeKind::Group { .. }) {
            *boxes.reach.get(&s.id)?
        } else {
            Renderer::reach_of(s, Affine::IDENTITY, *boxes.get(&s.id)?)?
        };
        bounds = Some(bounds.map_or(r, |b| b.union(r)));
    }
    let r = opts.view.affine().transform_rect_bbox(bounds?).inflate(4., 4.);
    if !(r.x0 >= 1. && r.y0 >= 1. && r.x1 < f64::from(opts.width - 1)
        && r.y1 < f64::from(opts.height - 1)) { return None; }
    let (x, y) = (r.x0.floor(), r.y0.floor());
    let mut local = opts.clone();
    local.width = (r.x1.ceil() - x) as u32;
    local.height = (r.y1.ceil() - y) as u32;
    local.view.origin_x -= x;
    local.view.origin_y -= y;
    Some((local, [x as usize, y as usize]))
}

enum DragSource {
    Borrowed,
    Worker(Option<std::sync::Arc<ProgressivePage>>),
}

// Bound the clone by descendants as well as top-level shape count. A
// single selected group may contain the entire drawing.
fn fits_drag_copy(s: &Shape, remaining: &mut usize, depth: usize, cancel: &AtomicBool) -> bool {
    if depth >= 128 || *remaining == 0 || is_cancelled(Some(cancel)) {
        return false;
    }
    *remaining -= 1;
    let mut child = |c: &Shape| fits_drag_copy(c, remaining, depth + 1, cancel);
    match &s.kind {
        ShapeKind::Group { children } => children.iter().all(child),
        ShapeKind::ClipFrame { frame, contents } => child(frame) && contents.iter().all(child),
        _ => true,
    }
}

fn visible_drag_copy(
    doc: &Document, page: PageId, shapes: &[&Shape], count: usize, cancel: &AtomicBool,
) -> Option<Document> {
    if count < 4096 || !doc.symbols.is_empty() || shapes.is_empty() { return None; }
    let mut remaining = (count / 8).min(4096);
    if shapes.len() > remaining
        || !shapes.iter().all(|s| fits_drag_copy(s, &mut remaining, 0, cancel))
    {
        return None;
    }
    let original = doc.page(page).ok()?;
    let mut local = Document::new("", original.size);
    local.metadata.fill_open_curves = doc.metadata.fill_open_curves;
    let target = local.pages.first_mut()?;
    target.id = page;
    target.background = original.background.clone();
    let list = &mut target.layers.first_mut()?.shapes;
    list.try_reserve_exact(shapes.len()).ok()?;
    for &shape in shapes {
        if is_cancelled(Some(cancel)) { return None; }
        list.push(shape.clone());
    }
    Some(local)
}

#[allow(clippy::too_many_arguments)]
fn render_drag(
    source: impl std::ops::Deref<Target = Document>,
    page: PageId,
    opts: &RenderOptions,
    ids: &[ShapeId],
    cancel: &AtomicBool,
    allow_margin: bool,
    mode: DragSource,
    offset: Option<&mut [usize; 2]>,
) -> Option<MovePlanes> {
    let doc = &*source;
    let pixels = u64::from(opts.width) * u64::from(opts.height);
    if ids.is_empty()
        || pixels == 0
        || pixels > MAX_PIXELS
        || is_cancelled(Some(cancel))
        || opts.wireframe
        || opts.simulate_overprints
        || opts.focus.is_some()
        || opts.preview.is_some()
        || opts.supersample.factor() > 1
    {
        return None;
    }
    let cached = match &mode {
        DragSource::Worker(p) => p.as_deref(),
        DragSource::Borrowed => None,
    };
    let layers = match cached {
        Some(p) => p.layers()?,
        None => doc.layers_drawn_for_page(page).ok()?,
    };
    let local_boxes = if cached.is_none() {
        Some(page_bounds_cache_in_view(
            &layers, Some(cancel), Some(visible_page_rect(opts)), &doc.symbols,
        )?)
    } else { None };
    let boxes = local_boxes.as_ref().or_else(|| cached?.bounds.get())?;
    // Candidate references borrow layers only. Release the grid before
    // validating the split, cloning visible objects or painting any pixels.
    let select = |index: Option<&PanIndex>| band_shapes(
        &doc.symbols, &layers, opts, &[(0, opts.height, 0, opts.height)],
        boxes, Some(cancel), index, None,
    );
    let shapes = match cached {
        Some(p) => p.with_damage_index(select),
        None => select(None),
    }??.pop()?;
    if matches!(&mode, DragSource::Worker(_)) {
        let count = layers.iter().map(|l| l.shapes.len()).sum();
        if let Some(local) = visible_drag_copy(doc, page, &shapes, count, cancel) {
            let visible_count = shapes.len();
            drop(shapes);
            drop(layers);
            drop(mode);
            drop(source);
            if std::env::var_os("TRACEDRAW_EDGE_TRACE").is_some() {
                log::info!(target: "tracedraw::edge_trace",
                    "move snapshot detached visible={visible_count} total={count}");
            }
            drop(local_boxes);
            if is_cancelled(Some(cancel)) { return None; }
            // Rebuild address-keyed caches for the owned shapes. The list
            // already includes visible master objects in final paint order.
            let layer = local.page(page).ok()?.layers.first()?;
            let layers = [std::borrow::Cow::Borrowed(layer)];
            let boxes = page_bounds_cache_in_view(
                &layers, Some(cancel), Some(visible_page_rect(opts)), &local.symbols,
            )?;
            let visible: Vec<_> = layer.shapes.iter().collect();
            return paint_drag(&local, page, opts, ids, cancel, allow_margin, &boxes, &visible, offset);
        }
        if std::env::var_os("TRACEDRAW_EDGE_TRACE").is_some() {
            log::info!(target: "tracedraw::edge_trace",
                "move snapshot shared visible={} total={count} symbols={}", shapes.len(), doc.symbols.len());
        }
    }
    paint_drag(doc, page, opts, ids, cancel, allow_margin, boxes, &shapes, offset)
}

#[allow(clippy::too_many_arguments)]
fn paint_drag(
    doc: &Document, page: PageId, opts: &RenderOptions, ids: &[ShapeId],
    cancel: &AtomicBool, allow_margin: bool, boxes: &PageBounds, shapes: &[&Shape], offset: Option<&mut [usize; 2]>,
) -> Option<MovePlanes> {
    if is_cancelled(Some(cancel)) { return None; }
    let mut selection = std::collections::HashSet::with_capacity(ids.len());
    for &id in ids {
        if is_cancelled(Some(cancel)) {
            return None;
        }
        selection.insert(id);
    }
    let start = shapes.iter().position(|s| is_cancelled(Some(cancel)) || selection.contains(&s.id))?;
    let (below, rest) = shapes.split_at(start);
    let len = rest
        .iter()
        .take_while(|s| !is_cancelled(Some(cancel)) && selection.contains(&s.id))
        .count();
    if is_cancelled(Some(cancel)) {
        return None;
    }
    let (middle, above) = rest.split_at(len);
    if len != ids.len() || len != selection.len() {
        log::info!(target: "tracedraw::edge_trace", "move planes refused selection run={len}");
        return None;
    }
    for (list, stationary) in [(middle, false), (above, true)] {
        if let Some(shape) = list.iter().find(|s| !independent(s, 0, stationary, cancel)) {
            if is_cancelled(Some(cancel)) {
                return None;
            }
            log::info!(target: "tracedraw::edge_trace",
                "move planes refused id={:?} stationary={stationary} effects={}",
                shape.id, shape.effects.len());
            return None;
        }
    }
    if is_cancelled(Some(cancel)) {
        return None;
    }
    let crop = offset.as_ref().and_then(|_| interior_drag(middle, boxes, opts));
    let moving = crop.as_ref().map_or(opts, |(view, _)| view);
    let count = if above.is_empty() { 1 } else { 2 };
    let bytes = render_memory::surface_bytes(opts.width, opts.height)?.checked_mul(count)?
        .checked_add(render_memory::surface_bytes(moving.width, moving.height)?)?;
    let _reservation = render_memory::reserve(bytes)?;
    let lease = std::sync::Arc::new(image_cache::FrameImageLease::planned(
        &boxes.raster_inputs,
        opts,
        1,
    ));
    let paint = |list: &[&Shape], clear: bool, opts: &RenderOptions| {
        if is_cancelled(Some(cancel)) {
            return None;
        }
        let surface = if clear {
            PaintSurface::Seed(render_memory::allocate(opts.width, opts.height)?)
        } else {
            PaintSurface::Reserved
        };
        // No original layers here: the covering-picture shortcut must never
        // see a bitmap from a different plane. Only the base paints paper.
        image_cache::with_frame_image(&lease, || {
            render_page_whole_seeded(
                doc,
                page,
                opts,
                Some(cancel),
                Some(boxes),
                Some(list),
                Some(&[]),
                None,
                surface,
                false,
                None,
            )
        })
    };
    let base = paint(below, false, opts)?;
    let mut moved = paint(middle, true, moving)?;
    if let (Some(out), Some((_, origin))) = (offset, &crop) {
        *out = *origin;
    }
    // Only rerender the moving selection when a device edge cuts its alpha.
    // The guard band also covers shadows whose silhouette starts off screen.
    let w = opts.width as usize;
    let mut _guard_reservation = None;
    if allow_margin && crop.is_none() && moved.pixels().chunks_exact(w).enumerate().any(|(i, row)| {
        if i == 0 || i + 1 == opts.height as usize {
            row.iter().any(|p| p.alpha() != 0)
        } else {
            row.first().into_iter().chain(row.last()).any(|p| p.alpha() != 0)
        }
    }) {
        let pad = opts.width.max(opts.height).div_ceil(8).min(256);
        let mut wide = opts.clone();
        wide.width = opts.width.checked_add(2 * pad)?;
        wide.height = opts.height.checked_add(2 * pad)?;
        wide.view.origin_x += f64::from(pad);
        wide.view.origin_y += f64::from(pad);
        if u64::from(wide.width) * u64::from(wide.height) <= MAX_PIXELS {
            if let Some(extra) = render_memory::surface_bytes(wide.width, wide.height)
                .and_then(render_memory::reserve)
            {
                if let Some(image) = paint(middle, true, &wide) {
                    _guard_reservation = extra;
                    moved = image;
                }
            }
        }
    }
    let upper = if above.is_empty() {
        None
    } else {
        Some(paint(above, true, opts)?)
    };
    (!is_cancelled(Some(cancel))).then_some(MovePlanes { base, moved, upper })
}

type Band = (u32, u32, u32, u32);

pub(super) struct StationarySplit<'a> {
    target: &'a Shape,
    opaque: Option<(&'a [tracedraw_core::Layer], (usize, usize))>,
    above: std::sync::OnceLock<Vec<Vec<(usize, usize)>>>,
    bands: std::sync::OnceLock<Vec<Band>>,
}

impl StationarySplit<'_> {
    pub(super) fn exclude_target(
        &self, lists: &mut [Vec<&Shape>], bands: &[Band], cancel: &AtomicBool,
    ) -> Option<()> {
        let mut found = false;
        if let Some((layers, cut)) = self.opaque {
            // Candidate lists can omit the old target in bands reached by
            // the new placement. Split each list by the global paint order.
            let mut above = Vec::with_capacity(lists.len());
            let mut remaining = 65536usize;
            for list in lists {
                let mut upper = Vec::new();
                let mut prefix = 0;
                let mut last = None;
                // Lists are in paint order. Never scan an earlier layer again.
                let mut first_layer = 0;
                for &s in list.iter() {
                    if is_cancelled(Some(cancel)) { return None; }
                    let addr = std::ptr::from_ref(s);
                    let slot = layers.iter().enumerate().skip(first_layer).find_map(|(li, layer)| {
                        let shapes = &layer.shapes;
                        if !shapes.as_ptr_range().contains(&addr) { return None; }
                        let i = (addr as usize - shapes.as_ptr() as usize) / std::mem::size_of::<Shape>();
                        std::ptr::eq(shapes.get(i)?, s).then_some((li, i))
                    })?;
                    if last.is_some_and(|prev| prev >= slot) { return None; }
                    first_layer = slot.0;
                    last = Some(slot);
                    if slot < cut {
                        prefix += 1;
                    } else if slot == cut {
                        found = true;
                    } else {
                        // Replay upper objects on the actual lower pixels.
                        // Flattening would round translucent edges twice.
                        if !independent(s, 0, true, cancel) || matches!(s.kind, ShapeKind::Bitmap { .. }) {
                            return None;
                        }
                        remaining = remaining.checked_sub(1)?;
                        upper.push(slot);
                    }
                }
                list.truncate(prefix);
                above.push(upper);
            }
            if !found || above.len() != bands.len() { return None; }
            self.above.set(above).ok()?;
            return self.bands.set(bands.to_vec()).ok();
        }
        for list in lists {
            for &shape in list.iter() {
                if std::ptr::eq(shape, self.target) {
                    found = true;
                } else if !independent(shape, 0, true, cancel) {
                    return None;
                }
            }
            list.retain(|s| !std::ptr::eq(*s, self.target));
        }
        if !found { return None; }
        self.bands.set(bands.to_vec()).ok()
    }
}

// These primitives have no effect halo. A translation cannot change the
// band layout, and each output pixel depends only on the same backdrop pixel.
fn local_primitive(shape: &Shape, depth: usize) -> bool {
    depth < 32 && shape.shadow.is_none() && shape.effects.is_empty()
        && shape.raster_fx.is_none() && shape.extra_fills.is_empty()
        && shape.extra_strokes.is_empty()
        && matches!(shape.fill, Fill::Solid(_) | Fill::None)
        && match &shape.kind {
            ShapeKind::Rect { .. } | ShapeKind::Ellipse { .. } | ShapeKind::Polygon { .. } => shape.stroke.is_none(),
            ShapeKind::Group { children } => children.iter().all(|s| local_primitive(s, depth + 1)),
            _ => false,
        }
}

/// A CPU underlay without one top-level selection. The separate bitmap
/// window, GPU suffix and rounded drag preview never enter this picture.
pub struct StationaryUnderlay {
    source: std::sync::Weak<Document>,
    page: PageId,
    location: (usize, usize, ShapeId),
    view: ViewTransform,
    complex_effects: bool,
    bands: Vec<Band>,
    smooth_bitmaps: bool,
    on_screen: bool,
    above: Option<Vec<Vec<(usize, usize)>>>,
    pixels: Pixmap,
}

impl StationaryUnderlay {
    fn accepts(opts: &RenderOptions) -> bool {
        !opts.draft && !opts.wireframe && !opts.simulate_overprints
            && opts.anti_alias && opts.preview.is_none() && opts.focus.is_none()
            && opts.supersample.factor() == 1
            && opts.view.zoom.is_finite() && opts.view.zoom > 0. && opts.view.stretch_y == 1.
            && opts.view.origin_x.fract() == 0. && opts.view.origin_y.fract() == 0.
            && (1..=1024 * 1024).contains(&(u64::from(opts.width) * u64::from(opts.height)))
    }

    /// Worker only. Retain no document geometry once the pixels are ready.
    pub fn prepare(
        doc: &std::sync::Arc<Document>, page: PageId, opts: &RenderOptions,
        id: ShapeId, cancel: &AtomicBool, prepared: Option<&ProgressivePage>,
    ) -> Option<Self> {
        if !Self::accepts(opts) || !doc.master.is_empty() || !doc.symbols.is_empty()
            || is_cancelled(Some(cancel))
        {
            return None;
        }
        let p = doc.page(page).ok()?;
        if p.background.is_some() { return None; }
        let (layer, index, target) = p.layers.iter().enumerate()
            .filter(|(_, l)| l.visible)
            .find_map(|(i, l)| l.shapes.iter().enumerate()
                .find(|(_, s)| s.visible && s.id == id).map(|(j, s)| (i, j, s)))?;
        if !independent(target, 0, false, cancel) || !local_primitive(target, 0) { return None; }
        let split = StationarySplit {
            target, bands: Default::default(), above: Default::default(),
            opaque: opts.paper.then_some((p.layers.as_slice(), (layer, index))),
        };
        let rows = DamageWindow {
            stationary: Some(&split), areas: &[], rows: (0, opts.height),
            search: (0, opts.width), output: (0, opts.width),
        };
        let prepared = prepared.filter(|p| p.matches(doc, page) && p.stable_pan.is_none());
        let pixels = render_page_in_bands_with_backdrop(
            doc, page, opts, Some(cancel), None, prepared, Some(rows),
        )?;
        Some(Self {
            source: std::sync::Arc::downgrade(doc), page, location: (layer, index, id),
            view: opts.view, complex_effects: opts.complex_effects,
            bands: split.bands.into_inner()?, pixels,
            above: split.above.into_inner(), smooth_bitmaps: opts.smooth_bitmaps, on_screen: opts.on_screen,
        })
    }

    /// Only for a certified translation from this exact source underlay.
    /// Repaint with the final transform at each original padded band origin.
    /// Paper bands replay the upper objects over the saved lower pixels.
    /// Transparent snapshots require disjoint alpha or ordinary damage rendering.
    pub fn translated(
        &self, source: &std::sync::Weak<Document>, doc: &Document,
        location: (usize, usize, ShapeId), opts: &RenderOptions, cancel: &AtomicBool,
    ) -> Option<Pixmap> {
        let size = (self.pixels.width(), self.pixels.height());
        let reason = if is_cancelled(Some(cancel)) { Some("cancelled") }
            else if !self.source.ptr_eq(source) { Some("source") }
            else if location != self.location { Some("location") }
            else if !Self::accepts(opts) { Some("options") }
            else if self.above.is_some() != opts.paper { Some("paper") }
            else if self.on_screen != opts.on_screen { Some("destination") }
            else if self.smooth_bitmaps != opts.smooth_bitmaps { Some("smoothing") }
            else if self.view != opts.view { Some("view") }
            else if self.complex_effects != opts.complex_effects { Some("effects") }
            else if size != (opts.width, opts.height) { Some("size") }
            else { None };
        if let Some(reason) = reason {
            if std::env::var_os("TRACEDRAW_EDGE_TRACE").is_some() {
                log::info!(target: "tracedraw::edge_trace",
                    "stationary rejected reason={reason} cached={size:?} requested={}x{}",
                    opts.width, opts.height);
            }
            return None;
        }
        let layers = &doc.page(self.page).ok()?.layers;
        let layer = layers.get(location.0)?;
        let shape = layer.shapes.get(location.1)?;
        if !layer.visible || !shape.visible || shape.id != location.2 { return None; }
        let (mut out, _output_reservation) = render_memory::surface(opts.width, opts.height)?;
        // Paper bands replace every output row, including transparent pixels.
        if self.above.is_none() {
            out.data_mut().copy_from_slice(self.pixels.data());
        }
        let stride = opts.width as usize;
        let mut o = opts.clone();
        for (i, &(top, bottom, start, end)) in self.bands.iter().enumerate() {
            o.view.origin_y = opts.view.origin_y - f64::from(start);
            o.height = end - start;
            if let Some(above) = &self.above {
                let upper = above.get(i)?;
                let mut candidates = Vec::with_capacity(upper.len() + 1);
                candidates.push(shape);
                for &(li, si) in upper {
                    if is_cancelled(Some(cancel)) { return None; }
                    candidates.push(layers.get(li)?.shapes.get(si)?);
                }
                let (mut seed, _reservation) = render_memory::surface(o.width, o.height)?;
                let src = self.pixels.pixels().get(start as usize * stride..end as usize * stride)?;
                seed.pixels_mut().copy_from_slice(src);
                let part = render_page_whole_seeded(
                    doc, self.page, &o, Some(cancel), None, Some(&candidates), Some(&[]),
                    None, PaintSurface::Seed(seed), false, None,
                )?;
                let src = part.pixels().get((top - start) as usize * stride..(bottom - start) as usize * stride)?;
                out.pixels_mut().get_mut(top as usize * stride..bottom as usize * stride)?.copy_from_slice(src);
                continue;
            }
            let part = render_page_whole_seeded(
                doc, self.page, &o, Some(cancel), None, Some(&[shape]), Some(&[]),
                None, PaintSurface::New, false, None,
            )?;
            let first = (top - start) as usize * stride;
            let dst = out.pixels_mut().get_mut(top as usize * stride..bottom as usize * stride)?;
            for (a, b) in dst.iter_mut().zip(part.pixels().get(first..)?) {
                if b.alpha() != 0 {
                    if a.alpha() != 0 { return None; }
                    *a = *b;
                }
            }
        }
        (!is_cancelled(Some(cancel))).then_some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracedraw_core::geometry::Size;

    fn rectangle(id: u64, x: f64, color: Color) -> Shape {
        let mut shape = Shape::new(
            ShapeId(id),
            ShapeKind::Rect {
                rect: Rect::new(x, 20., x + 40., 60.),
                radius: 0.,
                corners: None,
            },
        );
        shape.fill = Fill::Solid(color);
        shape.stroke = None;
        shape
    }

    #[test]
    fn stationary_underlay_requires_disjoint_alpha_and_the_same_source_and_camera() {
        use std::sync::Arc;
        let mut old = Document::new("move", Size::new(160., 100.));
        let page = old.pages[0].id;
        let mut selected = rectangle(101, 10., Color::BLACK);
        selected.opacity = 0.78;
        let mut cover = rectangle(102, 76., Color::BLACK);
        cover.opacity = 0.4;
        old.pages[0].layers[0].shapes.extend([selected, cover]);
        let old = Arc::new(old);
        let origin = Arc::downgrade(&old);
        let opts = RenderOptions {
            width: 160, height: 100,
            view: ViewTransform { zoom: 1., origin_x: 0., origin_y: 100., stretch_y: 1. },
            ..Default::default()
        };
        let stop = AtomicBool::new(false);
        let location = (0, 0, ShapeId(101));
        let base = StationaryUnderlay::prepare(&old, page, &opts, location.2, &stop, None).unwrap();
        let mut moved = (*old).clone();
        moved.pages[0].layers[0].shapes[0].transform = Affine::translate((12.25, 0.));
        let paint = |doc: &Document, source: &std::sync::Weak<Document>, o: &RenderOptions| {
            base.translated(source, doc, location, o, &stop)
        };
        let image = paint(&moved, &origin, &opts).unwrap();
        assert_eq!(image.data(), render_page(&moved, page, &opts).unwrap().data());
        let other = Arc::new((*old).clone());
        assert!(paint(&moved, &Arc::downgrade(&other), &opts).is_none());
        let mut changed = opts.clone();
        changed.view.origin_x += 1.;
        assert!(paint(&moved, &origin, &changed).is_none());
        assert!(paint(&moved, &origin, &RenderOptions { paper: true, ..opts.clone() }).is_none());
        moved.pages[0].layers[0].shapes[0].transform = Affine::translate((42., 0.));
        assert!(paint(&moved, &origin, &opts).is_none());
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(paint(&old, &origin, &opts).is_none());
    }

    #[test]
    fn stationary_underlay_keeps_paper_and_upper_shadow_in_order() {
        use std::sync::Arc;
        let mut old = Document::new("opaque", Size::new(160., 100.));
        let page = old.pages[0].id;
        let mut child = rectangle(104, 20., Color::BLACK);
        child.opacity = 0.78;
        let mut group = Shape::new(ShapeId(101), ShapeKind::Group { children: vec![child] });
        group.stroke = None;
        let mut cover = rectangle(102, 76., Color::Gray { v: 0.8 });
        cover.opacity = 0.4;
        cover.shadow = Some(tracedraw_core::Shadow {
            color: Color::BLACK, merge: MergeMode::Multiply, ..Default::default()
        });
        let lower = rectangle(103, 51., Color::Gray { v: 0.6 });
        old.pages[0].layers[0].shapes.extend([lower, group, cover]);
        let old = Arc::new(old);
        let opts = RenderOptions {
            width: 160, height: 100, paper: true,
            view: ViewTransform { zoom: 1., origin_x: 0., origin_y: 100., stretch_y: 1. },
            ..Default::default()
        };
        let stop = AtomicBool::new(false);
        let pos = (0, 1, ShapeId(101));
        let base = StationaryUnderlay::prepare(&old, page, &opts, pos.2, &stop, None).unwrap();
        let mut moved = (*old).clone();
        moved.pages[0].layers[0].shapes[1].transform = Affine::translate((42.25, 0.5));
        let paint = |o: &RenderOptions| base.translated(&Arc::downgrade(&old), &moved, pos, o, &stop);
        assert_eq!(paint(&opts).unwrap().data(), render_page(&moved, page, &opts).unwrap().data());
        assert!(paint(&RenderOptions { paper: false, ..opts.clone() }).is_none());
        assert!(paint(&RenderOptions { smooth_bitmaps: !opts.smooth_bitmaps, ..opts.clone() }).is_none());
    }

    #[test]
    fn sparse_drag_matches_borrowed_planes_with_transparency_and_shadow() {
        let mut doc = Document::new("preview", Size::new(100., 100.));
        let page = doc.pages[0].id;
        let mut cover = rectangle(103, 30., Color::BLACK);
        cover.opacity = 0.4;
        cover.shadow = Some(tracedraw_core::Shadow {
            color: Color::BLACK, merge: MergeMode::Multiply, ..Default::default()
        });
        let layer = &mut doc.pages[0].layers[0];
        layer.shapes.extend([rectangle(102, 20., Color::BLACK), cover]);
        layer.shapes.extend((0..4096).map(|i| rectangle(200 + i, 400., Color::BLACK)));
        let opts = RenderOptions {
            width: 100, height: 100, paper: true, complex_effects: true,
            view: ViewTransform { zoom: 1., origin_x: 0., origin_y: 100., stretch_y: 1. },
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let ids = [ShapeId(102)];
        let visible = [&doc.pages[0].layers[0].shapes[0], &doc.pages[0].layers[0].shapes[1]];
        let copy = visible_drag_copy(&doc, page, &visible, 4098, &cancel).unwrap();
        assert_eq!(copy.pages[0].layers[0].shapes.len(), 2);
        let reference = render_move_planes_with_margin(&doc, page, &opts, &ids, &cancel).unwrap();
        let source = std::sync::Arc::new(doc);
        let (cropped, [x, y]) = render_move_snapshot_cropped(
            source.clone(), page, &opts, &ids, &cancel, None,
        ).unwrap();
        assert!(x > 0 && y > 0);
        let mut restored = Pixmap::new(opts.width, opts.height).unwrap();
        composite_layer(&mut restored, &cropped.moved, (x as i32, y as i32), MergeMode::Normal);
        assert_eq!(restored.data(), reference.moved.data());
        assert_eq!(cropped.upper.unwrap().data(), reference.upper.as_ref().unwrap().data());
        let actual = render_move_snapshot(source.clone(), page, &opts, &ids, &cancel).unwrap();
        assert_eq!(actual.base.data(), reference.base.data());
        assert_eq!(actual.moved.data(), reference.moved.data());
        assert_eq!(actual.upper.unwrap().data(), reference.upper.unwrap().data());
        let page_cache = std::sync::Arc::new(ProgressivePage::new(source.clone(), page));
        {
            let layers = page_cache.layers().unwrap();
            let boxes = page_bounds_cache_in_view(&layers, None, None, &source.symbols).unwrap();
            assert!(page_cache.bounds.set(boxes).is_ok());
        }
        let reused = render_move_snapshot_prepared(
            source.clone(), page, &opts, &ids, &cancel, Some(page_cache),
        ).unwrap();
        assert_eq!(reused.base.data(), reference.base.data());
        assert_eq!(reused.moved.data(), reference.moved.data());
        assert_eq!(std::sync::Arc::strong_count(&source), 1);
        let group = Shape::new(ShapeId(105), ShapeKind::Group {
            children: vec![rectangle(106, 20., Color::BLACK)],
        });
        let mut budget = 1;
        assert!(!fits_drag_copy(&group, &mut budget, 0, &cancel));
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(render_move_snapshot(source, page, &opts, &ids, &cancel).is_none());
    }

    #[test]
    fn move_planes_stop_validation_after_cancel() {
        let group = Shape::new(
            ShapeId(102),
            ShapeKind::Group { children: vec![rectangle(101, 20., Color::BLACK)] },
        );
        let cancel = AtomicBool::new(false);
        assert!(independent(&group, 0, true, &cancel));
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(!independent(&group, 0, true, &cancel));
        assert!(!independent(&group, 0, false, &cancel));
    }

    #[test]
    fn move_planes_keep_upper_map_effects() {
        use tracedraw_core::live::Effect;
        let mut doc = Document::new("preview", Size::new(100., 100.));
        let page = doc.pages[0].id;
        let mut cover = rectangle(103, 50., Color::rgb8(170, 40, 20));
        cover.opacity = 0.6;
        cover.shadow = Some(tracedraw_core::Shadow {
            color: Color::BLACK,
            merge: MergeMode::Multiply,
            ..Default::default()
        });
        let opts = RenderOptions {
            width: 100,
            height: 100,
            paper: true,
            complex_effects: true,
            view: ViewTransform { zoom: 1., origin_x: 0., origin_y: 100., stretch_y: 1. },
            ..Default::default()
        };
        for effect in [
            Effect::Contour {
                steps: 2, offset: 0.12, outside: true, to_center: false, both: false,
                fill_to: Color::BLACK, outline_to: None, fill_end_to: None, color_blend: 0,
                corners: None, accel_objects: 0.0, accel_colors: 0.0,
            },
            Effect::GaussianBlur { radius: 1., pins: vec![] },
            Effect::Grain { amount: 0.2, size: 1., mono: false, seed: 8 },
        ] {
            cover.effects = vec![effect];
            assert!(!independent(&cover, 0, false, &AtomicBool::new(false)));
            doc.pages[0].layers[0].shapes = vec![
                rectangle(102, 20., Color::rgb8(20, 80, 130)), cover.clone(),
            ];
            let planes = render_move_planes(
                &doc, page, &opts, &[ShapeId(102)], &AtomicBool::new(false),
            ).unwrap();
            let mut composed = planes.base;
            composite_layer(&mut composed, &planes.moved, (7, 0), MergeMode::Normal);
            composite_layer(&mut composed, planes.upper.as_ref().unwrap(), (0, 0), MergeMode::Normal);
            doc.pages[0].layers[0].shapes[0].transform = Affine::translate((7., 0.));
            let full = render_page(&doc, page, &opts).unwrap();
            for (a, b) in composed.data().iter().zip(full.data()) {
                assert!(a.abs_diff(*b) <= 2, "premultiplied channel {a} vs {b}");
            }
        }
    }

    #[test]
    fn move_planes_keep_upper_cover_and_transparent_group_shadow() {
        let mut doc = Document::new("preview", Size::new(100., 100.));
        let page = doc.pages[0].id;
        let mut child = rectangle(101, 20., Color::rgb8(20, 80, 130));
        child.shadow = Some(tracedraw_core::Shadow::default());
        let mut group = Shape::new(
            ShapeId(102),
            ShapeKind::Group {
                children: vec![child],
            },
        );
        group.opacity = 0.6;
        group.stroke = None;
        let mut cover = rectangle(103, 50., Color::rgb8(170, 40, 20));
        cover.opacity = 0.5;
        doc.pages[0].layers[0].shapes =
            vec![rectangle(100, 5., Color::rgb8(210, 230, 100)), group, cover];
        let opts = RenderOptions {
            width: 100,
            height: 100,
            paper: true,
            view: ViewTransform {
                zoom: 1.,
                origin_x: 0.,
                origin_y: 100.,
                stretch_y: 1.,
            },
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let draw = |d: &Document, ids: &[ShapeId]| render_move_planes(d, page, &opts, ids, &cancel);
        assert!(draw(&doc, &[ShapeId(100), ShapeId(103)]).is_none());
        let planes = draw(&doc, &[ShapeId(102)]).unwrap();
        // Start with the right edge clipped. A reverse shift must recover
        // the hidden translucent child and its complete shadow.
        let mut clipped = opts.clone();
        clipped.view.origin_x = 41.;
        let reverse = render_move_planes_with_margin(&doc, page, &clipped, &[ShapeId(102)], &cancel).unwrap();
        let pad = (reverse.moved.width() - opts.width) / 2;
        assert!(pad > 0);
        assert_eq!(reverse.moved.height(), opts.height + 2 * pad);
        let mut returned = reverse.base;
        composite_layer(&mut returned, &reverse.moved, (-(pad as i32) - 12, -(pad as i32)), MergeMode::Normal);
        if let Some(top) = reverse.upper {
            composite_layer(&mut returned, &top, (0, 0), MergeMode::Normal);
        }
        doc.pages[0].layers[0].shapes[1].transform = Affine::translate((-12., 0.));
        let reference = render_page(&doc, page, &clipped).unwrap();
        assert!(returned.data().iter().zip(reference.data()).all(|(a, b)| a.abs_diff(*b) <= 2));
        let mut composed = planes.base;
        composite_layer(&mut composed, &planes.moved, (7, 0), MergeMode::Normal);
        composite_layer(
            &mut composed,
            planes.upper.as_ref().unwrap(),
            (0, 0),
            MergeMode::Normal,
        );
        doc.pages[0].layers[0].shapes[1].transform = Affine::translate((7., 0.));
        let full = render_page(&doc, page, &opts).unwrap();
        for (a, b) in composed.data().iter().zip(full.data()) {
            assert!(a.abs_diff(*b) <= 2, "premultiplied channel {a} vs {b}");
        }
        doc.pages[0].layers[0].shapes[2].shadow = Some(tracedraw_core::Shadow {
            color: Color::rgb8(255, 0, 0),
            merge: MergeMode::Multiply,
            ..Default::default()
        });
        assert!(draw(&doc, &[ShapeId(102)]).is_none());
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(draw(&doc, &[ShapeId(103)]).is_none());
    }
}
