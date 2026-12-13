#![cfg(not(target_arch = "wasm32"))]

use std::sync::{atomic::AtomicBool, Arc};
use tracedraw_core::geometry::{Rect, Size};
use tracedraw_core::{BezPath, Color, Document, Fill, Shape, ShapeKind};
use tracedraw_render::{
    visit_pan_chunks, visit_pan_patches, ProgressivePage, RenderOptions, ViewTransform,
};

#[test]
fn pan_chunks_publish_visible_tiles_first_with_correct_boundary_pixels() {
    let mut doc = Document::new("pan", Size::new(900.0, 300.0));
    let page = doc.pages[0].id;
    let layer = doc.layers_for_page(page).unwrap()[0].id;
    let id = doc.ids_mut().shape();
    let mut shape = Shape::new(
        id,
        ShapeKind::Rect {
            rect: Rect::new(245.0, 0.0, 270.0, 100.0),
            radius: 0.0,
            corners: None,
        },
    );
    shape.stroke = None;
    shape.fill = Fill::Solid(Color::rgb8(17, 42, 81));
    doc.layer_mut(layer).unwrap().shapes.push(shape);
    let doc = Arc::new(doc);
    let prepared = ProgressivePage::new_stable_pan(doc.clone(), page);
    let opts = RenderOptions {
        width: 800,
        height: 100,
        view: ViewTransform {
            origin_y: 100.0,
            ..RenderOptions::default().view
        },
        ..Default::default()
    };
    let stop = AtomicBool::new(false);
    let areas = [[240, 0, 530, 100], [0, 0, 240, 100], [530, 0, 800, 100]];
    let mut coverage = vec![0; 800 * 100];
    let mut positions = Vec::new();
    visit_pan_chunks(
        &doc,
        page,
        &opts,
        &areas,
        &stop,
        Some(&prepared),
        |[x, y], tile| {
            positions.push(x);
            for py in 0..tile.height() {
                for px in 0..tile.width() {
                    let wx = x + px;
                    coverage[((y + py) * 800 + wx) as usize] += 1;
                    let rgba = tile.pixel(px, py).unwrap();
                    if (245..270).contains(&wx) {
                        assert_eq!(
                            [rgba.red(), rgba.green(), rgba.blue(), rgba.alpha()],
                            [17, 42, 81, 255]
                        );
                    } else {
                        assert_eq!(rgba.alpha(), 0);
                    }
                }
            }
            Some(())
        },
    )
    .unwrap();
    assert_eq!(&positions[..3], &[240, 256, 512]);
    assert_eq!(positions[3], 0);
    assert!(coverage.iter().all(|&count| count == 1));

    let mut published = 0;
    let result = visit_pan_chunks(&doc, page, &opts, &areas, &stop, Some(&prepared), |_, _| {
        published += 1;
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        Some(())
    });
    assert_eq!(result, None);
    assert_eq!(published, 1);
}

#[test]
fn a_curve_keeps_the_same_pixels_across_strips_and_a_pan_reversal() {
    let mut doc = Document::new("pan", Size::new(1300.0, 460.0));
    let page = doc.pages[0].id;
    let layer = doc.layers_for_page(page).unwrap()[0].id;
    let mut path = BezPath::new();
    let point = |i: f64| {
        let a = i * std::f64::consts::TAU / 2400.0;
        let r = 89.0 + 13.0 * (a * 81.0).sin() + 7.0 * (a * 9.0).cos();
        (32.0 + r * a.cos(), 155.0 + 0.91 * r * a.sin())
    };
    path.move_to(point(0.0));
    for i in 1..2400 {
        let i = f64::from(i);
        path.curve_to(point(i - 2.0 / 3.0), point(i - 1.0 / 3.0), point(i));
    }
    path.close_path();
    let mut shape = Shape::new(
        doc.ids_mut().shape(),
        ShapeKind::Path { path, closed: true },
    );
    shape.fill = Fill::Solid(Color::rgb8(47, 101, 215));
    shape.stroke = None;
    doc.layer_mut(layer).unwrap().shapes.push(shape);
    let doc = Arc::new(doc);
    let strips = ProgressivePage::new_stable_pan(doc.clone(), page);
    let cancel = AtomicBool::new(false);
    let (width, height, shift) = (960u32, 640u32, 191u32);
    let mut opts = RenderOptions {
        width,
        height,
        view: ViewTransform {
            zoom: 2.25,
            origin_x: -24.0,
            origin_y: 855.0,
            stretch_y: 1.0,
        },
        ..Default::default()
    };
    let read = |opts: &RenderOptions, area, prepared: &ProgressivePage| {
        let mut bytes = None;
        visit_pan_patches(
            &doc,
            page,
            opts,
            &[area],
            &cancel,
            Some(prepared),
            |_, p| {
                bytes = Some(p.take());
                Some(())
            },
        )
        .expect("render");
        bytes.expect("patch")
    };
    let full = |opts: &RenderOptions| {
        // A fresh cache proves stability does not depend on reusing this tile.
        let cold = ProgressivePage::new_stable_pan(doc.clone(), page);
        read(opts, [0, 0, width, height], &cold)
    };
    let mut old = full(&opts);
    assert!(old.iter().any(|&byte| byte != 0));
    let stride = width as usize * 4;
    let shift_bytes = shift as usize * 4;
    for right in [true, true, false, false] {
        opts.view.origin_x += if right {
            -f64::from(shift)
        } else {
            f64::from(shift)
        };
        let next = full(&opts);
        let area = if right {
            [width - shift, 0, width, height]
        } else {
            [0, 0, shift, height]
        };
        let edge = read(&opts, area, &strips);
        let mut stitched = Vec::with_capacity(next.len());
        for (y, ((before, after), strip)) in old
            .chunks_exact(stride)
            .zip(next.chunks_exact(stride))
            .zip(edge.chunks_exact(shift_bytes))
            .enumerate()
        {
            if right {
                assert!(
                    before[shift_bytes..] == after[..stride - shift_bytes],
                    "overlap row {y}"
                );
                assert!(
                    strip == &after[stride - shift_bytes..],
                    "right edge row {y}"
                );
                stitched.extend_from_slice(&before[shift_bytes..]);
                stitched.extend_from_slice(strip);
            } else {
                assert!(
                    before[..stride - shift_bytes] == after[shift_bytes..],
                    "overlap row {y}"
                );
                assert!(strip == &after[..shift_bytes], "left edge row {y}");
                stitched.extend_from_slice(strip);
                stitched.extend_from_slice(&before[..stride - shift_bytes]);
            }
        }
        assert!(stitched == next, "stitched frame");
        old = stitched;
    }
}

#[test]
fn offscreen_shadow_crosses_a_world_tile_on_pan_and_reversal() {
    let mut doc = Document::new("shadow crossing tile", Size::new(400.0, 120.0));
    let page = doc.pages[0].id;
    let mut caster = Shape::new(
        doc.ids_mut().shape(),
        ShapeKind::Rect {
            rect: Rect::new(124.0, 36.0, 156.0, 76.0),
            radius: 0.0,
            corners: None,
        },
    );
    caster.stroke = None;
    caster.fill = Fill::Solid(Color::rgb8(210, 70, 30));
    caster.shadow = Some(tracedraw_core::Shadow {
        offset: tracedraw_core::geometry::Vec2::new(50.4, 0.0),
        blur: 5.0,
        opacity: 0.8,
        ..Default::default()
    });
    doc.pages[0].layers[0].shapes.push(caster);
    let doc = Arc::new(doc);
    let prepared = ProgressivePage::new_stable_pan(doc.clone(), page);
    let width = 64;
    let height = 96;
    let options = RenderOptions {
        width: 340,
        height,
        view: ViewTransform {
            zoom: 1.25,
            origin_x: 0.0,
            origin_y: 128.0,
            stretch_y: 1.0,
        },
        paper: false,
        ..Default::default()
    };
    // The uncut reference includes the whole caster and blur on the same device grid.
    let reference = tracedraw_render::render_page(&doc, page, &options).unwrap();
    let alpha = |x| reference.pixel(x, 48).unwrap().alpha();
    assert!(alpha(240) > alpha(255) && alpha(255) > alpha(256) && alpha(256) > 0);
    assert_eq!(alpha(280), 0);
    let stop = AtomicBool::new(false);
    for start in [224, 240, 224] {
        // The caster ends at device x=195. Only its feathered shadow is visible.
        let mut opts = options.clone();
        opts.width = width;
        opts.view.origin_x = -f64::from(start);
        let seam = 256 - start;
        let strips = [[0, 0, seam, height], [seam, 0, width, height]];
        let mut covered = Vec::new();
        visit_pan_chunks(
            &doc,
            page,
            &opts,
            &strips,
            &stop,
            Some(&prepared),
            |[x, y], tile| {
                covered.push([x, y, tile.width(), tile.height()]);
                for row in 0..tile.height() {
                    for col in 0..tile.width() {
                        let world_x = start + x + col;
                        let world_y = y + row;
                        assert_eq!(
                            tile.pixel(col, row),
                            reference.pixel(world_x, world_y),
                            "view starts at {start}, world pixel ({world_x}, {world_y})"
                        );
                    }
                }
                Some(())
            },
        )
        .expect("exact shadow tiles");
        assert_eq!(covered, [[0, 0, seam, height], [seam, 0, width - seam, height]]);
    }
}

// The same prepared page can render transparency for output and paper for the editor.
#[test]
fn stable_pan_keeps_paper_and_transparent_tiles_separate() {
    let doc = Arc::new(Document::new("paper", Size::new(100., 100.)));
    let page = doc.pages[0].id;
    let prepared = ProgressivePage::new_stable_pan(doc.clone(), page);
    let stop = AtomicBool::new(false);
    for paper in [false, true, false] {
        let opts = RenderOptions {
            width: 100,
            height: 100,
            paper,
            view: ViewTransform { origin_y: 100., ..RenderOptions::default().view },
            ..Default::default()
        };
        let mut got = None;
        visit_pan_patches(&doc, page, &opts, &[[0, 0, 100, 100]], &stop, Some(&prepared), |_, p| {
            got = p.pixel(50, 50);
            Some(())
        }).expect("tile");
        let rgba = got.expect("interior pixel");
        assert_eq!(rgba.alpha(), if paper { 255 } else { 0 });
        if paper { assert_eq!(rgba.red(), 255); }
    }
}
