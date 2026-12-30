use super::*;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracedraw_core::geometry::{Rect as PageRect, Size};
use tracedraw_core::{Color, Fill, Shape, ShapeKind};

fn scene() -> (Context, Raster, Arc<Document>, Rect, View) {
    let ctx = Context::default();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 160.0));
    let mut doc = Document::new("cold viewport", Size::new(300.0, 200.0));
    let mut shape = Shape::new(
        ShapeId(42),
        ShapeKind::Rect {
            rect: PageRect::new(40.0, 25.0, 145.0, 65.0),
            radius: 4.0,
            corners: None,
        },
    );
    shape.fill = Fill::Solid(Color::rgb8(230, 48, 95));
    shape.stroke = None;
    doc.pages[0].layers[0].shapes.push(shape);
    let doc = Arc::new(doc);
    let raster = Raster {
        snapshot: Some(doc.clone()),
        main_viewport: Some(screen),
        strict_sharp: true,
        fixed_pan_sheet: true,
        cache_pan_regions: true,
        threaded: true,
        margin: 32,
        ..Default::default()
    };
    let view = View {
        zoom: 2.0,
        origin: egui::pos2(16.0, 160.0),
    };
    (ctx, raster, doc, screen, view)
}

fn frame(ctx: &Context, raster: &mut Raster, doc: &Document, screen: Rect, view: &View) {
    frame_at_revision(ctx, raster, doc, screen, view, 1);
}

fn display_input() -> egui::RawInput {
    let mut input = egui::RawInput::default();
    input
        .viewports
        .get_mut(&egui::ViewportId::ROOT)
        .unwrap()
        .native_pixels_per_point = Some(1.25);
    input
}

fn frame_at_revision(
    ctx: &Context,
    raster: &mut Raster,
    doc: &Document,
    screen: Rect,
    view: &View,
    revision: u64,
) -> crate::raster::TestFrame {
    crate::raster::test_frame(&ctx, display_input(), |ui| {
        raster.texture(
            ui.ctx(),
            doc,
            doc.pages[0].id,
            view,
            screen.expand(160.0),
            None,
            revision,
            false,
            false,
            true,
            false,
            None,
            None,
        );
        raster.strict_frame(view, ui.ctx().pixels_per_point(), screen);
    })
}

fn finish_cold_mosaic(
    ctx: &Context,
    raster: &mut Raster,
    doc: &Document,
    screen: Rect,
    view: &View,
) {
    frame(ctx, raster, doc, screen, view);
    // Model a UI paint between two worker messages even on a machine
    // where this small document can finish during a single frame.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let job = raster.job.as_mut().expect("cold worker");
        let _ = crate::raster::test_frame(&ctx, display_input(), |ui| job.take_bands(ui.ctx()));
        if job.pan_parts.as_ref().is_some_and(|p| !p.is_empty()) {
            break;
        }
        assert!(Instant::now() < deadline, "no exact cold tiles");
        std::thread::sleep(Duration::from_millis(2));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        frame(ctx, raster, doc, screen, view);
        if raster.composite_pan.is_some() && raster.job.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "cold mosaic did not finish");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn node_autoscroll_and_object_drag_keep_the_cold_mosaic() {
    static TURNS: Turns = Turns::new();
    let (ctx, mut raster, doc, screen, view) = scene();
    raster.turns = Some(&TURNS);
    finish_cold_mosaic(&ctx, &mut raster, &doc, screen, &view);
    let mut offset = view;
    offset.pan(egui::vec2(-8.0, 4.0));
    for target in [view, offset] {
        raster.strict_sharp = false;
        let (primary, at) = raster
            .node_drag_picture(doc.pages[0].id, 1, &target)
            .unwrap();
        let at = raster.align_pan_picture(primary, at, &target, 1.25);
        let expected = target
            .rect_to_screen(raster.composite_pan.as_ref().unwrap().area)
            .intersect(screen);
        let mut clips = Vec::new();
        let covered =
            raster.paint_other_pieces(primary, &target, 1.25, screen, &[], |_, _, clip| {
                clips.push(clip)
            });
        assert!(!clips.is_empty());
        clips.extend(crate::canvas::outside(at.intersect(screen), &covered));
        assert!(crate::canvas::outside(expected, &clips).is_empty());
        for (i, a) in clips.iter().enumerate() {
            assert!(!clips[..i].iter().any(|b| a.intersect(*b).is_positive()));
        }
    }
    // Pick switches the entire view to a prior frame while its exact live
    // preview is being rendered, including every texture of that frame.
    raster.strict_sharp = true;
    raster.requested_picture.as_mut().unwrap().preview = Some((
        [ShapeId(42)].into_iter().collect(),
        Affine::translate((4.0, 2.0)).as_coeffs(),
    ));
    let (exact, fallback) = raster.strict_frame(&view, 1.25, screen);
    assert!(exact.is_empty());
    assert!(fallback.len() > 1 && regions_cover(screen, &fallback));
    assert_eq!(raster.render_count(), 1);
}

#[test]
fn release_after_a_cold_mosaic_patches_existing_textures() {
    static TURNS: Turns = Turns::new();
    let (ctx, mut raster, mut doc, screen, view) = scene();
    raster.turns = Some(&TURNS);
    let old = PageRect::new(92.0, 48.0, 96.0, 52.0);
    let new = PageRect::new(98.0, 48.0, 102.0, 52.0);
    let shape = &mut Arc::make_mut(&mut doc).pages[0].layers[0].shapes[0];
    shape.kind = ShapeKind::Rect {
        rect: old,
        radius: 0.0,
        corners: None,
    };
    raster.snapshot = Some(doc.clone());
    finish_cold_mosaic(&ctx, &mut raster, &doc, screen, &view);
    let ids: Vec<_> = raster
        .composite_pan
        .as_ref()
        .unwrap()
        .pieces
        .iter()
        .map(|p| p.texture.id())
        .collect();
    assert!(ids.len() > 1);
    assert!(raster.has_move_seed(doc.pages[0].id, 1));
    raster.retain_before_move_commit(1);
    Arc::make_mut(&mut doc).pages[0].layers[0].shapes[0].transform = Affine::translate((6.0, 0.0));
    raster.snapshot = Some(doc.clone());
    raster.move_damage = Some((2, [old, new]));
    let mut uploaded = 0;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let out = frame_at_revision(&ctx, &mut raster, &doc, screen, &view, 2);
        for (id, updates) in &out.textures_delta.set {
            if *id == TextureId::default() {
                continue;
            }
            assert!(ids.contains(id));
            for patch in updates {
                assert!(patch.pos.is_some());
                uploaded += patch.image.width() * patch.image.height();
            }
        }
        if raster
            .composite_pan
            .as_ref()
            .is_some_and(|f| f.key.revision == 2)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "move was not committed to resident tiles"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        (1..2_000).contains(&uploaded),
        "uploaded {uploaded} damage texels"
    );
    assert_eq!(raster.render_count(), 2);
}

#[test]
fn cold_viewport_queues_exact_visible_tiles_without_a_reserve_surface() {
    static TURNS: Turns = Turns::new();
    let (ctx, mut raster, doc, screen, view) = scene();
    raster.turns = Some(&TURNS);
    let hold = Arc::new(std::sync::Mutex::new(()));
    let gate = hold.lock().unwrap();
    raster.hold = Some(hold.clone());
    frame(&ctx, &mut raster, &doc, screen, &view);
    let job = raster.job.as_ref().expect("cold worker");
    assert_eq!(job.size, (400, 200));
    let bands = job.bands.as_ref().expect("cold exact tile channel");
    drop(gate);
    let (at, first, approximate) = {
        let start = std::time::Instant::now();
        loop {
            if let Ok(tile) = bands.try_recv() {
                break tile;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "missing cold tile");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    assert!(!approximate);
    assert!(first.pixels().len() < 400 * 200);
    assert!(at[0] as usize + first.resolution()[0] <= 400 && at[1] as usize + first.resolution()[1] <= 200);
}

#[test]
fn first_pan_shares_cold_page_preparation_and_exact_overlapping_rgba() {
    static TURNS: Turns = Turns::new();
    let (ctx, mut raster, doc, screen, mut view) = scene();
    raster.turns = Some(&TURNS);
    let wait_for_view = |raster: &mut Raster, view: &View, renders: u64| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            frame(&ctx, raster, &doc, screen, view);
            if raster.render_count() >= renders && raster.job.is_none() {
                let image = raster
                    .composite_pan
                    .as_ref()
                    .and_then(|c| c.pixels.clone())
                    .or_else(|| {
                        raster
                            .pan_pixels
                            .as_ref()
                            .filter(|(_, stable)| *stable)
                            .map(|(image, _)| image.clone())
                    });
                if let Some(image) = image {
                    return image;
                }
            }
            assert!(Instant::now() < deadline, "exact viewport did not finish");
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    let cold = wait_for_view(&mut raster, &view, 1);
    let prepared = raster.progressive_page.clone().expect("cold geometry");
    view.pan(egui::vec2(-160.0, 0.0));
    let panned = wait_for_view(&mut raster, &view, 2);
    assert!(Arc::ptr_eq(
        &prepared,
        raster.progressive_page.as_ref().unwrap()
    ));
    assert_eq!(raster.render_count(), 2);
    assert_eq!(cold.resolution(), [400, 200]);
    assert_eq!(panned.resolution(), cold.resolution());
    let mut nonuniform = false;
    for (old, new) in cold
        .pixels()
        .chunks_exact(400)
        .zip(panned.pixels().chunks_exact(400))
    {
        assert_eq!(&old[200..], &new[..200]);
        nonuniform |= old[200..].windows(2).any(|p| p[0] != p[1]);
    }
    assert!(nonuniform);
}
