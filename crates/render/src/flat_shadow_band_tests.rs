use super::{
    band_layout, band_shapes, blur_margin, page_bounds_cache, render_page_whole_with_backdrop,
    PanIndex, RenderOptions, ViewTransform,
};
use std::sync::atomic::AtomicBool;
use tracedraw_core::geometry::{Rect, Size, Vec2};
use tracedraw_core::live::Effect;
use tracedraw_core::{Color, Document, Fill, Shadow, Shape, ShapeId, ShapeKind};

#[test]
fn indexed_bands_cull_distant_flat_shadows_and_keep_a_visible_cast() {
    let shadowed = |id, offset| {
        let mut shape = Shape::new(
            ShapeId(id),
            ShapeKind::Rect {
                rect: Rect::new(260.0, 97.0, 284.0, 113.0),
                radius: 0.0,
                corners: None,
            },
        );
        shape.fill = Fill::Solid(Color::BLACK);
        shape.stroke = None;
        shape.shadow = Some(Shadow {
            blur: 2.0,
            offset: Vec2::new(offset, 0.0),
            ..Default::default()
        });
        shape
    };
    let visible_cast = shadowed(1, -230.0);
    let mut distant = shadowed(2, 15.0);
    // Grain stays within the cast reach even without a pan index.
    distant.effects.push(Effect::Grain {
        amount: 0.3,
        size: 0.13,
        mono: true,
        seed: 12,
    });
    let mut doc = Document::new("Shadow bands", Size::new(400.0, 200.0));
    let page = doc.pages[0].id;
    doc.pages[0].layers[0].shapes = vec![visible_cast, distant];
    let opts = RenderOptions {
        width: 128,
        height: 128,
        view: ViewTransform {
            zoom: 1.0,
            origin_x: 0.0,
            origin_y: 128.0,
            stretch_y: 1.0,
        },
        ..Default::default()
    };
    let layers = doc.layers_drawn_for_page(page).expect("layers");
    let bounds = page_bounds_cache(&layers, None).expect("bounds");
    let cancel = AtomicBool::new(false);
    let index = PanIndex::new(&layers, &bounds, &doc.symbols, &cancel).expect("index");
    let bands = band_layout(opts.height, 2, blur_margin(2.0, opts.view.zoom)).expect("bands");
    let plan = |index: Option<&PanIndex>| {
        band_shapes(
            &doc.symbols,
            &layers,
            &opts,
            &bands,
            &bounds,
            Some(&cancel),
            index,
            None,
        )
        .expect("not cancelled")
        .expect("bands indexed")
    };
    let unindexed = plan(None);
    assert!(unindexed
        .iter()
        .flatten()
        .all(|shape| shape.id == ShapeId(1)));
    assert!(unindexed[0].iter().any(|shape| shape.id == ShapeId(1)));
    let indexed = plan(Some(&index));
    assert!(indexed.iter().flatten().all(|shape| shape.id == ShapeId(1)));
    assert!(indexed[0].iter().any(|shape| shape.id == ShapeId(1)));

    for ((_, _, start, end), (candidates, direct)) in
        bands.into_iter().zip(indexed.into_iter().zip(unindexed))
    {
        let mut band = opts.clone();
        band.height = end - start;
        band.view.origin_y -= f64::from(start);
        let render = |candidates: Option<&[&Shape]>| {
            render_page_whole_with_backdrop(
                &doc,
                page,
                &band,
                None,
                Some(&bounds),
                candidates,
                Some(&layers),
                None,
            )
            .expect("rendered band")
        };
        let actual = render(Some(&candidates));
        assert_eq!(actual.data(), render(None).data());
        assert_eq!(actual.data(), render(Some(&direct)).data());
        if start == 0 {
            assert!(actual.pixel(40, 23).expect("shadow pixel").alpha() > 0);
        }
    }
}

#[test]
fn painted_contour_excludes_distant_bands_but_keeps_the_offset_cast() {
    let mut shape = Shape::new(
        ShapeId(42),
        ShapeKind::Rect {
            rect: Rect::new(250., 94., 270., 112.),
            radius: 0.,
            corners: None,
        },
    );
    shape.fill = Fill::Solid(Color::BLACK);
    shape.stroke = None;
    shape.shadow = Some(Shadow {
        offset: Vec2::new(-210., 0.),
        blur: 1.,
        ..Default::default()
    });
    shape.effects.push(Effect::Contour {
        steps: 2,
        offset: 3.,
        outside: true,
        to_center: false,
        both: false,
        fill_to: Color::BLACK,
        outline_to: None,
        fill_end_to: None,
        color_blend: 0,
        corners: None,
        accel_objects: 0.,
        accel_colors: 0.,
    });
    let mut doc = Document::new("Contour bands", Size::new(400., 200.));
    let page = doc.pages[0].id;
    doc.pages[0].layers[0].shapes = vec![shape];
    let layers = doc.layers_drawn_for_page(page).unwrap();
    let boxes = page_bounds_cache(&layers, None).unwrap();
    let opts = RenderOptions {
        width: 128,
        height: 128,
        complex_effects: true,
        view: ViewTransform {
            zoom: 1.,
            origin_x: 0.,
            origin_y: 128.,
            stretch_y: 1.,
        },
        ..Default::default()
    };
    let bands = [(0, 64, 0, 72), (64, 128, 56, 128)];
    let plan = |view: &RenderOptions| {
        band_shapes(
            &doc.symbols,
            &layers,
            view,
            &bands,
            &boxes,
            None,
            None,
            None,
        )
        .unwrap()
        .unwrap()
    };
    assert_eq!(plan(&opts).iter().map(Vec::len).sum::<usize>(), 2);
    let paint = |view: &RenderOptions, list: Option<&[&Shape]>| {
        render_page_whole_with_backdrop(
            &doc,
            page,
            view,
            None,
            Some(&boxes),
            list,
            Some(&layers),
            None,
        )
        .unwrap()
    };
    let full = paint(&opts, None);
    assert!(full.pixel(50, 25).unwrap().alpha() > 0);
    let lists = plan(&opts);
    assert_eq!(lists[0].len(), 1);
    assert!(lists[1].is_empty());
    for ((_, _, y, end), list) in bands.into_iter().zip(lists) {
        let mut band = opts.clone();
        band.height = end - y;
        band.view.origin_y -= f64::from(y);
        assert_eq!(paint(&band, Some(&list)).data(), paint(&band, None).data());
    }
    let mut compressed = opts.clone();
    compressed.view.stretch_y = 0.5;
    assert_eq!(plan(&compressed).iter().map(Vec::len).sum::<usize>(), 2);
    let fresh = page_bounds_cache(&layers, None).unwrap();
    assert!(super::band_shadow_reach(&layers[0].shapes[0], &fresh).is_none());
}
#[test]
#[ignore = "Requires the four-layer TRACEDRAW_MAP_FIXTURE"]
fn contour_cast_map_comparison() {
    use std::sync::Arc;
    let bytes = std::fs::read(std::env::var_os("TRACEDRAW_MAP_FIXTURE").unwrap()).unwrap();
    let mut document = Document::from_tdraw_bytes(&bytes).unwrap();
    drop(bytes);
    let page = document.pages[0].id;
    let layers = &mut document.pages[0].layers;
    assert_eq!(layers.len(), 4);
    for (i, layer) in layers.iter_mut().enumerate() {
        layer.visible = i == 1;
    }
    let doc = Arc::new(document);
    let cancel = AtomicBool::new(false);
    let prepare = |enabled: bool| {
        let p = super::ProgressivePage::new(doc.clone(), page);
        let mut bounds = page_bounds_cache(&p.layers().unwrap(), None).unwrap();
        assert!(!bounds.contour_casts.is_empty());
        if !enabled {
            bounds.contour_casts.clear();
        }
        assert!(p.bounds.set(bounds).is_ok());
        p
    };
    let pages = [prepare(false), prepare(true)];
    let render = |i: usize, zoom: f64, x: f64, y: f64| {
        let opts = RenderOptions {
            width: 1151,
            height: 807,
            complex_effects: true,
            view: ViewTransform {
                zoom,
                origin_x: -x * zoom,
                origin_y: y * zoom,
                stretch_y: 1.,
            },
            ..Default::default()
        };
        let mut stats = None;
        let start = std::time::Instant::now();
        let image = super::render_page_progressive_prepared(
            &doc,
            page,
            &opts,
            &cancel,
            400,
            &|_, _| {},
            Some(&pages[i]),
            true,
            |report| stats = Some(report.stats),
        )
        .unwrap();
        let ms = start.elapsed().as_millis();
        let s = stats.expect("multiple bands");
        eprintln!(
            "cache={i} zoom={zoom} ms={ms} bands={} candidates={} always={}",
            s.bands, s.candidate_entries, s.shadow_always
        );
        (image, s.candidate_entries)
    };
    for (round, (zoom, x, y)) in [
        (0.4308, -737.17, 1349.94),
        (1.3613, 178.65, 840.39),
        (1.3613, 62.65, 951.75),
        (1.3484, -115.68, 849.57),
        (0.4308, -737.17, 1349.94),
        (1.3613, 178.65, 840.39),
    ]
    .into_iter()
    .enumerate()
    {
        let first = (round + usize::from(std::env::var_os("TRACEDRAW_CACHE_FIRST").is_some())) % 2;
        let (a, na) = render(first, zoom, x, y);
        let (b, nb) = render(1 - first, zoom, x, y);
        assert!(a.data() == b.data(), "pixels differ on round {round}");
        if round > 0 {
            assert!(if first == 0 { na > nb } else { nb > na });
        }
    }
}
#[test]
fn transparent_prefix_preserves_sparse_rows_and_partial_blocks() {
    let mut layer = super::Pixmap::new(347, 80).unwrap();
    assert!(super::trim_layer(&mut layer, 1).is_none());
    for (x, y) in [(346, 52), (320, 56), (201, 79)] {
        layer.data_mut()[(y * 347 + x) * 4 + 3] = 127;
    }
    let original = layer.clone();
    let (dx, dy) = super::trim_layer(&mut layer, 1).unwrap();
    assert_eq!((dx, dy), (192, 52));
    for y in 0..original.height() {
        for x in 0..original.width() {
            let alpha = if x < dx || y < dy {
                0
            } else {
                layer.pixel(x - dx, y - dy).unwrap().alpha()
            };
            assert_eq!(alpha, original.pixel(x, y).unwrap().alpha());
        }
    }
}

#[test]
#[ignore = "Requires the four-layer TRACEDRAW_MAP_FIXTURE and an isolated test process"]
fn overview_map_comparison() {
    use std::sync::{atomic::Ordering, Arc};
    let bytes = std::fs::read(std::env::var_os("TRACEDRAW_MAP_FIXTURE").unwrap()).unwrap();
    let mut doc = Document::from_tdraw_bytes(&bytes).unwrap();
    drop(bytes);
    let page = doc.pages[0].id;
    assert_eq!(doc.pages[0].layers.len(), 4);
    for (i, layer) in doc.pages[0].layers.iter_mut().enumerate() {
        layer.visible = i == 1;
    }
    let doc = Arc::new(doc);
    let cancel = AtomicBool::new(false);
    let shift = std::env::var("TRACEDRAW_PASS_ORDER")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    use super::effect_scratch::probe;
    let experiment = std::env::var("TRACEDRAW_BUFFER_TEST").unwrap_or_default();
    let variants: &[bool] = match experiment.as_str() {
        "off" => &[false],
        "on" => &[true],
        "compare" => &[false, true],
        _ => &[true; 4],
    };
    let mut reference = Vec::new();
    for (j, &enabled) in variants.iter().enumerate() {
        probe::ENABLED.store(enabled, Ordering::Relaxed);
        let mode = if experiment.is_empty() { (j + shift) % 4 } else { 3 };
        super::TRIM_PASSES.store(mode as u8, Ordering::Relaxed);
        let prepared = super::ProgressivePage::new(doc.clone(), page);
        for (k, (zoom, x, y)) in [
            (0.4308, -737.17, 1349.94),
            (1.3613, 178.65, 840.39),
            (1.3613, 62.65, 951.75),
            (0.4308, -737.17, 1349.94),
        ]
        .into_iter()
        .enumerate()
        {
            let opts = RenderOptions {
                width: 1151,
                height: 807,
                complex_effects: true,
                view: ViewTransform {
                    zoom,
                    origin_x: -x * zoom,
                    origin_y: y * zoom,
                    stretch_y: 1.,
                },
                ..Default::default()
            };
            let mut prep = 0;
            let start = std::time::Instant::now();
            let image = super::render_page_progressive_prepared(
                &doc,
                page,
                &opts,
                &cancel,
                400,
                &|_, _| {},
                Some(&prepared),
                true,
                |r| prep = (r.geometry + r.candidates).as_millis(),
            )
            .unwrap();
            eprintln!(
                "mode={mode} step={k} ms={} prep={prep}",
                start.elapsed().as_millis()
            );
            eprintln!("pool={enabled} requested={} reused={}",
                probe::REQUESTED.swap(0, Ordering::Relaxed),
                probe::REUSED.swap(0, Ordering::Relaxed));
            if variants.len() == 1 {
                continue;
            }
            if j == 0 {
                reference.push(image);
            } else {
                assert!(reference[k].data() == image.data(), "view {k} mode {mode}");
            }
        }
    }
    probe::ENABLED.store(true, Ordering::Relaxed);
    super::TRIM_PASSES.store(3, Ordering::Relaxed);
}
#[test]
fn immutable_underlay_matches_regular_and_honours_cancel() {
    let mut doc = Document::new("Underlay", Size::new(400., 200.));
    let mut s = Shape::new(
        ShapeId(1),
        ShapeKind::Rect {
            rect: Rect::new(20., 10., 110., 100.),
            radius: 0.,
            corners: None,
        },
    );
    s.fill = Fill::Solid(Color::BLACK);
    s.shadow = Some(Shadow {
        blur: 2.,
        ..Default::default()
    });
    doc.pages[0].layers[0].shapes.push(s);
    let page = doc.pages[0].id;
    let doc = std::sync::Arc::new(doc);
    let p = super::ProgressivePage::new(doc.clone(), page);
    let opts = RenderOptions {
        width: 900,
        height: 700,
        ..Default::default()
    };
    assert!(p.render_underlay(&opts, &AtomicBool::new(true)).is_none());
    assert!(p.bounds.get().is_none());
    let c = AtomicBool::new(false);
    let image = p.render_underlay(&opts, &c).unwrap();
    assert!(
        image.data()
            == super::render_page_cancellable(&doc, page, &opts, &c)
                .unwrap()
                .data()
    );
    assert!(image.data() == p.render_underlay(&opts, &c).unwrap().data());
}
#[test]
#[ignore]
fn shared_underlay_map() {
    let bytes = std::fs::read(std::env::var_os("TRACEDRAW_MAP_FIXTURE").unwrap()).unwrap();
    let mut doc = Document::from_tdraw_bytes(&bytes).unwrap();
    drop(bytes);
    let page = doc.pages[0].id;
    assert_eq!(doc.pages[0].layers.len(), 4);
    for (i, l) in doc.pages[0].layers.iter_mut().enumerate() {
        l.visible = i == 1;
    }
    let doc = std::sync::Arc::new(doc);
    let c = AtomicBool::new(false);
    let shift = std::env::var("TRACEDRAW_PASS_ORDER")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let mut reference = None;
    for j in 0..4 {
        let mode = (j + shift) % 4;
        let p = super::ProgressivePage::new(doc.clone(), page);
        let view = |zoom, x: f64, y: f64| RenderOptions {
            width: 1151,
            height: 807,
            complex_effects: true,
            view: ViewTransform {
                zoom,
                origin_x: -x * zoom,
                origin_y: y * zoom,
                stretch_y: 1.,
            },
            ..Default::default()
        };
        let opts = view(0.4308, -737.17, 1349.94);
        let start = std::time::Instant::now();
        let cold = if mode & 1 != 0 {
            p.render_underlay(&opts, &c)
        } else {
            super::render_page_cancellable(&doc, page, &opts, &c)
        }
        .unwrap();
        let open = start.elapsed().as_millis();
        let mut prep = 0;
        let start = std::time::Instant::now();
        let zoom = super::render_page_progressive_prepared(
            &doc,
            page,
            &view(1.3613, 178.65, 840.39),
            &c,
            400,
            &|_, _| {},
            Some(&p),
            true,
            |r| prep = (r.geometry + r.candidates).as_millis(),
        )
        .unwrap();
        let zoom_ms = start.elapsed().as_millis();
        let start = std::time::Instant::now();
        let strips = super::render_pan_patches_prepared(
            &doc,
            page,
            &view(1.3613, 178.65 + 158. / 1.3613, 840.39 + 152. / 1.3613),
            &[[0, 0, 1151, 152], [993, 152, 1151, 807]],
            &c,
            (mode & 2 != 0).then_some(&p),
            |_, _| {},
        )
        .unwrap();
        eprintln!(
            "mode={mode} open={open} zoom={zoom_ms} prep={prep} pan={}",
            start.elapsed().as_millis()
        );
        let images = std::iter::once(cold)
            .chain([zoom])
            .chain(strips)
            .collect::<Vec<_>>();
        for (i, (a, b)) in reference
            .get_or_insert_with(|| images.clone())
            .iter()
            .zip(images)
            .enumerate()
        {
            assert!(a.data() == b.data(), "mode {mode} image {i}");
        }
    }
}
