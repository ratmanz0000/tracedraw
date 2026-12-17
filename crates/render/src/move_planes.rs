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

fn independent(shape: &Shape, depth: usize) -> bool {
    if !shape.visible {
        return true;
    }
    if depth >= 64
        || shape.wrap_text
        || !shape.effects.is_empty()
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
        ShapeKind::Group { children } => children.iter().all(|s| independent(s, depth + 1)),
        ShapeKind::ClipFrame { frame, contents } => {
            independent(frame, depth + 1) && contents.iter().all(|s| independent(s, depth + 1))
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
    let selection: std::collections::HashSet<_> = ids.iter().copied().collect();
    let start = shapes.iter().position(|s| selection.contains(&s.id))?;
    let (below, rest) = shapes.split_at(start);
    let len = rest
        .iter()
        .take_while(|s| selection.contains(&s.id))
        .count();
    if len != ids.len() || len != selection.len() || !rest.iter().all(|s| independent(s, 0)) {
        return None;
    }
    let (middle, above) = rest.split_at(len);
    let count = if above.is_empty() { 2 } else { 3 };
    let bytes = render_memory::surface_bytes(opts.width, opts.height)?.checked_mul(count)?;
    let _reservation = render_memory::reserve(bytes)?;
    let lease = std::sync::Arc::new(image_cache::FrameImageLease::planned(
        &boxes.raster_inputs,
        opts,
        1,
    ));
    let paint = |list: &[&Shape], clear: bool| {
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
    let base = paint(below, false)?;
    let moved = paint(middle, true)?;
    let upper = if above.is_empty() {
        None
    } else {
        Some(paint(above, true)?)
    };
    Some(MovePlanes { base, moved, upper })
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
