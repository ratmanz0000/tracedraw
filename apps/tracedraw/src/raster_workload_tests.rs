use super::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn report_ui_times(stage: &str, times: &mut [Duration]) {
    times.sort_unstable();
    if let Some(maximum) = times.last() {
        let p95 = times[(times.len() * 95).div_ceil(100) - 1];
        println!("ui_stage={stage} frames={} p95={p95:?} max={maximum:?}", times.len());
    }
}

// Exercise the desktop scheduler and epaint publication with the external 160k drawing.
// This measures submitted canvas pixels. The OS compositor is outside this harness.
#[test]
#[ignore = "requires TRACEDRAW_BENCH_DOCUMENT pointing at the 160k workload"]
fn exact_viewport_workload_160k() {
    run_viewport_workload(Workload::Viewport);
}

#[test]
#[ignore = "requires TRACEDRAW_BENCH_DOCUMENT pointing at the 160k workload"]
fn zoom_return_under_critical_pressure_160k_4k() {
    run_viewport_workload(Workload::CriticalZoomReturn);
}

#[test]
#[ignore = "requires TRACEDRAW_BENCH_DOCUMENT pointing at the 160k workload"]
fn display_quality_cache_160k_4k() {
    let draft = tracedraw_render::DraftQuality::current();
    let smooth = tracedraw_render::smooth_bitmaps();
    let result = std::panic::catch_unwind(|| {
        tracedraw_render::set_sharpen_reduced(false);
        tracedraw_render::set_tiny_text_strips(false);
        tracedraw_render::set_quick_curves(false);
        tracedraw_render::set_smooth_bitmaps(true);
        run_viewport_workload(Workload::DisplayQuality);
    });
    tracedraw_render::set_sharpen_reduced(draft.sharpen_reduced);
    tracedraw_render::set_tiny_text_strips(draft.tiny_text_strips);
    tracedraw_render::set_quick_curves(draft.quick_curves);
    tracedraw_render::set_smooth_bitmaps(smooth);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Workload {
    Viewport,
    DisplayQuality,
    CriticalZoomReturn,
}

#[test]
#[ignore = "requires TRACEDRAW_BENCH_DOCUMENT pointing at the 160k workload"]
fn group_exit_160k_4k() {
    tracedraw_text::install();
    let path = std::env::var_os("TRACEDRAW_BENCH_DOCUMENT").expect("160k drawing");
    let mut doc = tracedraw_io::load_native(std::path::PathBuf::from(path)).expect("load");
    let group = doc.ids_mut().shape();
    let page = &mut doc.pages[0];
    assert_eq!(page.layers.iter().map(|l| l.shapes.len()).sum::<usize>(), 160_101);
    // The fixture has only flat layers. Group two adjacent real shapes
    // without changing their stacking order or writing to the source file.
    let layer = page.layers.iter_mut().max_by_key(|l| l.shapes.len()).expect("dense layer");
    let mid = layer.shapes.len() / 2;
    let children: Vec<_> = layer.shapes.drain(mid..mid + 2).collect();
    let center = children[0].bounds().center();
    layer.shapes.insert(mid, tracedraw_core::Shape::new(group, tracedraw_core::ShapeKind::Group { children }));
    let page = page.id;
    let ctx = Context::default();
    let ppp = 1.25;
    let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3840., 2160.) / ppp);
    let sheet = fixed_pan_sheet_rect(viewport, ppp, 8192, 32);
    let zoom = 3.0;
    let view = View {
        zoom,
        origin: viewport.center() - egui::vec2(center.x as f32, -center.y as f32) * zoom,
    };
    let clock = Instant::now();
    let mut raster = Raster::default();
    let mut drive = |doc: &Arc<Document>, revision, active: bool, stage: &str| {
        let started = Instant::now();
        let before = raster.render_count();
        let mut uploads = 0;
        let mut bytes = 0;
        loop {
            let mut input = egui::RawInput {
                time: Some(clock.elapsed().as_secs_f64()),
                max_texture_side: Some(8192),
                ..Default::default()
            };
            input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().native_pixels_per_point = Some(ppp);
            let mut ready = false;
            let mut visible = Vec::new();
            let full = ctx.run_ui(input, |ui| {
                raster.sync_group_focus(active, 1, page, revision);
                raster.snapshot = Some(doc.clone());
                raster.threaded = true;
                raster.main_viewport = Some(viewport);
                raster.strict_sharp = !active;
                raster.cache_pan_regions = true;
                raster.fixed_pan_sheet = !active && sheet.is_some();
                raster.margin = if raster.fixed_pan_sheet { 32 } else { 0 };
                let screen = if active { viewport } else { sheet.unwrap_or(viewport) };
                let main = raster.texture(ui.ctx(), doc, page, &view, screen, None,
                    revision, false, false, true, false, active.then(|| (vec![group], 0.35)), None);
                raster.snapshot = None;
                if active {
                    ready = main.is_some() && raster.key.as_ref().is_some_and(|k|
                        k.focus.is_some() && k.revision == revision && !raster.picture_failed);
                } else {
                    let (exact, fallback) = raster.strict_frame(&view, ppp, viewport);
                    ready = regions_cover(viewport, &exact);
                    visible = exact;
                    if stage == "unchanged" {
                        assert!(ready && raster.job.is_none(), "ordinary view must be ready immediately");
                    }
                    if stage == "edited" && !ready {
                        visible.extend(fallback);
                        assert!(regions_cover(viewport, &visible), "uncovered canvas on group exit");
                    }
                }
            });
            for (&id, updates) in &full.textures_delta.set {
                if id == TextureId::Managed(0) { continue; }
                for update in updates {
                    uploads += 1;
                    bytes += update.image.size().iter().product::<usize>() * 4;
                }
            }
            if ready && raster.job.is_none() {
                let jobs = raster.render_count() - before;
                println!("focus={stage} jobs={jobs} uploads={uploads} bytes={bytes} elapsed={:?}", started.elapsed());
                if stage == "unchanged" {
                    assert_eq!((jobs, uploads, bytes), (0, 0, 0));
                }
                if stage == "edited" {
                    assert!(jobs > 0 && uploads > 0);
                    assert!(raster.focus_cover.is_none());
                }
                return visible;
            }
            assert!(started.elapsed() < Duration::from_secs(300), "{stage}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let mut doc = Arc::new(doc);
    let initial = drive(&doc, 1, false, "ordinary");
    drive(&doc, 1, true, "enter");
    assert_eq!(initial, drive(&doc, 1, false, "unchanged"));
    drive(&doc, 1, true, "reenter");
    let shape = Arc::make_mut(&mut doc).shape_mut(group).expect("group");
    let tracedraw_core::ShapeKind::Group { children } = &mut shape.kind else { panic!("group") };
    children[0].transform = Affine::translate((2.0, 0.0)) * children[0].transform;
    drive(&doc, 2, true, "change");
    drive(&doc, 2, false, "edited");
}

fn run_viewport_workload(workload: Workload) {
    let _ = env_logger::try_init();
    tracedraw_text::install();
    let path = std::env::var_os("TRACEDRAW_BENCH_DOCUMENT").expect("160k drawing");
    let doc = Arc::new(tracedraw_io::load_native(std::path::PathBuf::from(path)).unwrap());
    let page = &doc.pages[0];
    assert_eq!(
        page.layers.iter().map(|l| l.shapes.len()).sum::<usize>(),
        160_101
    );
    let ctx = Context::default();
    let ppp = 1.25;
    let is_4k = workload != Workload::Viewport;
    let (width, height) = if is_4k { (3840, 2160) } else { (1379, 658) };
    let viewport = Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(width as f32, height as f32) / ppp,
    );
    let fixed = fixed_pan_sheet_rect(viewport, ppp, 8192, 32);
    let sheet = fixed.unwrap_or(viewport);
    let make_raster = || Raster {
        snapshot: Some(doc.clone()),
        main_viewport: Some(viewport),
        strict_sharp: true,
        cache_pan_regions: true,
        fixed_pan_sheet: fixed.is_some(),
        threaded: true,
        margin: if fixed.is_some() { 32 } else { 0 },
        ..Default::default()
    };
    let mut raster = make_raster();
    let mut textures = HashMap::<TextureId, ColorImage>::new();
    let clock = Instant::now();
    let mut drive = |raster: &mut Raster, name: &str, view: View, stop_on_first_upload: bool| {
        let start = Instant::now();
        let old_jobs = raster.render_count();
        let mut uploads = 0;
        let mut pixels = 0;
        let mut first_update = None;
        let mut first_visible = None;
        let mut fully_visible = None;
        let mut saw_partial = false;
        let mut ui_times = Vec::new();
        loop {
            let mut regions = Vec::new();
            let mut input = egui::RawInput {
                time: Some(clock.elapsed().as_secs_f64()),
                max_texture_side: Some(8192),
                ..Default::default()
            };
            input
                .viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .native_pixels_per_point = Some(ppp);
            let ui_start = Instant::now();
            let mut full = ctx.run_ui(input, |ui| {
                raster.texture(
                    ui.ctx(),
                    &doc,
                    page.id,
                    &view,
                    sheet,
                    None,
                    1,
                    false,
                    false,
                    true,
                    false,
                    None,
                    None,
                );
                regions = raster.strict_frame(&view, ppp, viewport).0;
            });
            ui_times.push(ui_start.elapsed());
            let covered = regions_cover(viewport, &regions);
            if name == "4k-critical-return-a" {
                assert!(covered, "the first return frame has a hole in its exact coverage");
                assert!(raster.job.is_none(), "a resident zoom started a new job");
            }
            if !regions.is_empty() {
                first_visible.get_or_insert(start.elapsed());
                saw_partial |= !covered;
            }
            if covered {
                fully_visible.get_or_insert(start.elapsed());
            }
            for (id, updates) in full.textures_delta.set.drain() {
                if id == TextureId::Managed(0) {
                    continue;
                } // egui font atlas
                for update in updates {
                    let egui::ImageData::Color(image) = update.image;
                    uploads += 1;
                    pixels += image.pixels().len();
                    first_update.get_or_insert(start.elapsed());
                    if let Some([x, y]) = update.pos {
                        let target = textures.get_mut(&id).expect("resident texture");
                        for (row, src) in image.pixels().chunks_exact(image.resolution()[0]).enumerate() {
                            let pos = (row + y) * target.resolution()[0] + x;
                            target.pixels_mut()[pos..pos + src.len()].copy_from_slice(src);
                        }
                    } else {
                        textures.insert(id, (*image).clone());
                    }
                }
            }
            for id in full.textures_delta.free.drain() {
                textures.remove(&id);
            }
            if stop_on_first_upload && pixels > 0 && !covered && raster.job.is_some() {
                report_ui_times(name, &mut ui_times);
                let jobs = raster.render_count() - old_jobs;
                println!(
                    "stage={name} interrupted jobs={jobs} uploads={uploads} bytes={} elapsed={:?}",
                    pixels * 4,
                    start.elapsed()
                );
                return (None, jobs, pixels);
            }
            if raster.job.is_none() && covered {
                let mut composed = ColorImage::filled([width, height], egui::Color32::TRANSPARENT);
                for (id, at) in regions.into_iter().rev() {
                    let source = &textures[&id];
                    let x0 = (at.left() * ppp).round() as isize;
                    let y0 = (at.top() * ppp).round() as isize;
                    assert_eq!((at.width() * ppp).round() as usize, source.resolution()[0]);
                    assert_eq!((at.height() * ppp).round() as usize, source.resolution()[1]);
                    let left = x0.max(0);
                    let right = (x0 + source.resolution()[0] as isize).min(width as isize);
                    if left >= right {
                        continue;
                    }
                    for y in y0.max(0)..(y0 + source.resolution()[1] as isize).min(height as isize) {
                        let src = (y - y0) as usize * source.resolution()[0] + (left - x0) as usize;
                        let dst = y as usize * width + left as usize;
                        let count = (right - left) as usize;
                        composed.pixels_mut()[dst..dst + count]
                            .copy_from_slice(&source.pixels()[src..src + count]);
                    }
                }
                let jobs = raster.render_count() - old_jobs;
                report_ui_times(name, &mut ui_times);
                println!("stage={name} jobs={jobs} uploads={uploads} bytes={} first_upload={first_update:?} first_visible={first_visible:?} fully_visible={fully_visible:?} settled={:?}",
                    pixels * 4, start.elapsed());
                if name == "cold" {
                    assert!(
                        saw_partial,
                        "the first visible pixels waited for the full viewport"
                    );
                }
                if is_4k && jobs == 0 {
                    assert_eq!(uploads, 0, "{name}: a resident texture was uploaded again");
                }
                if let Some(dir) = std::env::var_os("TRACEDRAW_CAPTURE_RGBA") {
                    let bytes: Vec<u8> = composed.pixels().iter().flat_map(|p| p.to_array()).collect();
                    std::fs::write(std::path::PathBuf::from(dir).join(format!("{name}.rgba")), bytes).unwrap();
                }
                return (Some(composed), jobs, pixels);
            }
            assert!(
                start.elapsed() < Duration::from_secs(300),
                "timeout in {name}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    if is_4k {
        let (bitmap, bitmap_width) = page.layers.iter().flat_map(|layer| &layer.shapes)
            .find_map(|s| match s.kind {
                tracedraw_core::ShapeKind::Bitmap { rect, width_px, .. } => Some((rect, width_px)),
                _ => None,
            })
            .expect("the embedded background bitmap");
        // Put the bitmap's pixels between the nearest and bilinear thresholds.
        let zoom = (1.25 * f64::from(bitmap_width) / bitmap.width()) as f32 / ppp;
        let center = bitmap.center();
        let a = View {
            zoom,
            origin: viewport.center() - egui::vec2(center.x as f32, -center.y as f32) * zoom,
        };
        let mut b = a;
        b.zoom_at(viewport.center(), 0.8);
        let (initial, jobs, _) = drive(&mut raster, "4k-a-cold", a, false);
        assert_eq!(jobs, 1);
        let initial = initial.unwrap();
        if workload == Workload::CriticalZoomReturn {
            raster.retention_budget = RetentionBudget::Critical;
            raster.trim_retained_textures();
            let (_, jobs, _) = drive(&mut raster, "4k-critical-new-b", b, false);
            assert_eq!(jobs, 1);
            let (returned, jobs, pixels) = drive(&mut raster, "4k-critical-return-a", a, false);
            assert_eq!((jobs, pixels), (0, 0));
            assert!(returned.unwrap().pixels() == initial.pixels());
            println!("stage=4k-critical-return-a matching_rgba_bytes={}", width * height * 4);
            return;
        }
        let (reference_b, jobs, _) = drive(&mut raster, "4k-b-cold", b, false);
        assert_eq!(jobs, 1);
        let reference_b = reference_b.unwrap();
        for (name, set) in [
            ("sharpen-reduced", tracedraw_render::set_sharpen_reduced as fn(bool)),
            ("tiny-text-strips", tracedraw_render::set_tiny_text_strips),
            ("quick-curves", tracedraw_render::set_quick_curves),
        ] {
            set(true);
            let (shown, jobs, pixels) = drive(&mut raster, name, b, false);
            assert_eq!((jobs, pixels), (0, 0), "{name}");
            assert!(shown.unwrap().pixels() == reference_b.pixels(), "{name}: changed RGBA");
            println!("stage={name} resident_hit=1 matching_rgba_bytes={}", width * height * 4);
        }
        let (returned, jobs, pixels) = drive(&mut raster, "4k-return-a", a, false);
        assert_eq!((jobs, pixels), (0, 0));
        assert!(returned.unwrap().pixels() == initial.pixels());
        println!("stage=4k-return-a resident_hit=1 matching_rgba_bytes={}", width * height * 4);

        tracedraw_render::set_smooth_bitmaps(false);
        let (nearest, jobs, pixels) = drive(&mut raster, "4k-smooth-off", a, false);
        assert_eq!(jobs, 1);
        assert!(pixels > 0);
        let nearest = nearest.unwrap();
        assert!(nearest.pixels() != initial.pixels(), "smoothing did not change any sample");
        let mut fresh = make_raster();
        let (fresh_nearest, jobs, _) = drive(&mut fresh, "4k-smooth-off-cold-reference", a, false);
        assert_eq!(jobs, 1);
        assert!(fresh_nearest.unwrap().pixels() == nearest.pixels(), "cached tiles used the wrong smoothing");
        println!("stage=4k-smooth-off matching_cold_rgba_bytes={}", width * height * 4);

        tracedraw_render::set_smooth_bitmaps(true);
        let (restored, jobs, pixels) = drive(&mut raster, "4k-smooth-restored", a, false);
        assert_eq!((jobs, pixels), (0, 0));
        assert!(restored.unwrap().pixels() == initial.pixels());
        println!("stage=4k-smooth-restored resident_hit=1 matching_rgba_bytes={}", width * height * 4);
        return;
    }
    let a = View {
        zoom: 0.3715,
        origin: viewport.center() + egui::vec2(-600.0, 600.0) * 0.3715,
    };
    let (initial, jobs, pixels) = drive(&mut raster, "cold", a, false);
    let initial = initial.unwrap();
    assert_eq!((jobs, pixels), (1, width * height));
    let shift = 690;
    let mut pan = a;
    pan.pan(egui::vec2(-(shift as f32) / ppp, 0.0));
    let (moved, jobs, pixels) = drive(&mut raster, "pan-half", pan, false);
    let moved = moved.unwrap();
    assert_eq!((jobs, pixels), (1, shift * height));
    for (old, new) in initial
        .pixels()
        .chunks_exact(width)
        .zip(moved.pixels().chunks_exact(width))
    {
        assert!(
            old[shift..] == new[..width - shift],
            "pan changed the overlap"
        );
    }
    let (returned, jobs, pixels) = drive(&mut raster, "reverse", a, false);
    assert_eq!((jobs, pixels), (0, 0));
    assert!(initial.pixels() == returned.unwrap().pixels());
    let mut b = a;
    b.zoom_at(viewport.center(), 0.5);
    let (_, jobs, _) = drive(&mut raster, "zoom-out", b, false);
    assert_eq!(jobs, 1);
    let (returned, jobs, pixels) = drive(&mut raster, "zoom-back", a, false);
    assert_eq!((jobs, pixels), (0, 0));
    assert!(initial.pixels() == returned.unwrap().pixels());

    // The newly uncovered half now intersects the dense right half of the page.
    let zoom = width as f32 / (ppp * 1350.0);
    let wide = View {
        zoom,
        origin: viewport.center() + egui::vec2(-300.0, 600.0) * zoom,
    };
    let mut close = wide;
    close.zoom_at(viewport.center(), 2.25);
    drive(&mut raster, "close-left", close, false);
    let (left, _, _) = drive(&mut raster, "wide-left", wide, false);
    let mut right = wide;
    right.pan(egui::vec2(-(shift as f32) / ppp, 0.0));
    let (interrupted, jobs, _) = drive(&mut raster, "wide-pan", right, true);
    assert!(
        interrupted.is_none(),
        "expected a partially published visible edge"
    );
    assert_eq!(jobs, 1);
    let (back, jobs, pixels) = drive(&mut raster, "reverse-in-flight", wide, false);
    assert_eq!((jobs, pixels), (0, 0));
    assert!(back.unwrap().pixels() == left.unwrap().pixels());
    let (_, jobs, pixels) = drive(&mut raster, "back-to-close", close, false);
    assert_eq!((jobs, pixels), (0, 0));
}
