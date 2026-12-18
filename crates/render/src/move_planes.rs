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
    render_drag(doc, page, opts, ids, cancel, false)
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
    render_drag(doc, page, opts, ids, cancel, true)
}

fn render_drag(
    doc: &Document,
    page: PageId,
    opts: &RenderOptions,
    ids: &[ShapeId],
    cancel: &AtomicBool,
    allow_margin: bool,
) -> Option<MovePlanes> {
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
    let layers = doc.layers_drawn_for_page(page).ok()?;
    let boxes = page_bounds_cache_in_view(
        &layers,
        Some(cancel),
        Some(visible_page_rect(opts)),
        &doc.symbols,
    )?;
    // Share one visibility pass between the three surfaces. Candidate order
    // already includes master layers and matches normal band rendering.
    let shapes = band_shapes(
        &doc.symbols,
        &layers,
        opts,
        &[(0, opts.height, 0, opts.height)],
        &boxes,
        Some(cancel),
        None,
        None,
    )??
    .pop()?;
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
    let count = if above.is_empty() { 2 } else { 3 };
    let bytes = render_memory::surface_bytes(opts.width, opts.height)?.checked_mul(count)?;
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
                Some(&boxes),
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
    let mut moved = paint(middle, true, opts)?;
    // Only rerender the moving selection when a device edge cuts its alpha.
    // The guard band also covers shadows whose silhouette starts off screen.
    let w = opts.width as usize;
    let mut _guard_reservation = None;
    if allow_margin && moved.pixels().chunks_exact(w).enumerate().any(|(i, row)| {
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
