//! Candidate and pixel checks for the finite reach of solid transparency masks.

use super::{
    band_shapes, bounded_solid_mask, padded_mask_view, page_bounds_cache, render_page_whole_in,
    visible_page_rect, BandCandidateStats, PanIndex, Preview, RenderOptions, ViewTransform,
    MASK_CULL_ENABLED,
};
use std::sync::atomic::AtomicBool;
use tracedraw_core::geometry::{rect_path, Affine, Rect, Size};
use tracedraw_core::live::{Effect, MergeMode};
use tracedraw_core::{Color, Document, Fill, PageId, Shape, ShapeId, ShapeKind, Stroke};

const BANDS: [(u32, u32, u32, u32); 3] = [(0, 32, 0, 32), (32, 64, 32, 64), (64, 96, 64, 96)];

fn without_mask_culling<T>(draw: impl FnOnce() -> T) -> T {
    struct Reset<'a>(&'a std::cell::Cell<bool>, bool);
    impl Drop for Reset<'_> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }
    MASK_CULL_ENABLED.with(|flag| {
        let _reset = Reset(flag, flag.replace(false));
        draw()
    })
}

fn options(zoom: f64) -> RenderOptions {
    RenderOptions {
        width: 96,
        height: 96,
        view: ViewTransform {
            zoom,
            origin_x: 0.25,
            origin_y: 96.0,
            stretch_y: 1.0,
        },
        ..Default::default()
    }
}

fn band_options(opts: &RenderOptions, start: u32, end: u32) -> RenderOptions {
    let mut part = opts.clone();
    part.height = end - start;
    part.view.origin_y -= f64::from(start);
    part
}

fn scene(shapes: Vec<Shape>) -> (Document, PageId) {
    let mut doc = Document::new("Masks", Size::new(800.0, 800.0));
    let page = doc.pages[0].id;
    doc.pages[0].layers[0].shapes = shapes.into();
    (doc, page)
}

fn path(id: u64, rect: Rect, color: Color) -> Shape {
    let mut shape = Shape::new(
        ShapeId(id),
        ShapeKind::Path {
            path: rect_path(rect, 0.0),
            closed: true,
        },
    );
    shape.fill = Fill::Solid(color);
    shape.stroke = None;
    shape
}

fn masked(id: u64, rect: Rect, merge: MergeMode) -> Shape {
    let mut shape = path(id, rect, Color::rgb8(211, 73, 146));
    shape.effects.push(Effect::Transparency {
        mask: Fill::Solid(Color::rgb8(128, 128, 128)),
        merge,
        target: 2,
    });
    shape
}

fn group(id: u64, children: Vec<Shape>, transform: Affine) -> Shape {
    let mut shape = Shape::new(ShapeId(id), ShapeKind::Group { children });
    shape.stroke = None;
    shape.transform = transform;
    shape
}

#[test]
fn only_the_proven_solid_mask_case_gets_finite_reach() {
    let base = || masked(1, Rect::new(5.0, 10.0, 20.0, 30.0), MergeMode::Multiply);
    assert!(bounded_solid_mask(&base()));
    assert!(bounded_solid_mask(&masked(
        2,
        Rect::new(5.0, 10.0, 20.0, 30.0),
        MergeMode::Screen,
    )));
    let mut with_outline = base();
    with_outline.stroke = Some(Stroke::new(Color::BLACK, 1.0));
    assert!(!bounded_solid_mask(&with_outline));
    let mut with_feather = base();
    with_feather.effects.push(Effect::Feather { radius: 3.0 });
    assert!(!bounded_solid_mask(&with_feather));
    let mut fill_only = base();
    if let Effect::Transparency { target, .. } = &mut fill_only.effects[0] {
        *target = 0;
    }
    assert!(!bounded_solid_mask(&fill_only));
}

#[test]
fn solid_masks_leave_other_bands_without_changing_a_pixel() {
    for (zoom, anti_alias) in [(1.0, true), (0.125, true), (1.0, false)] {
        let rect = |x0, y0, x1, y1| Rect::new(x0 / zoom, y0 / zoom, x1 / zoom, y1 / zoom);
        let backdrop = path(1, rect(-2.0, -2.0, 99.0, 99.0), Color::rgb8(194, 145, 65));
        let screen = masked(2, rect(8.0, 79.25, 19.0, 87.25), MergeMode::Screen);
        let multiply = masked(5, rect(0.0, 0.0, 14.0, 13.0), MergeMode::Multiply);
        let nested = group(
            3,
            vec![group(4, vec![multiply], Affine::rotate(0.1))],
            Affine::translate((30.375 / zoom, 26.25 / zoom)),
        );
        let far_group = group(
            6,
            vec![masked(7, rect(8.5, 5.5, 19.0, 35.0), MergeMode::Multiply)],
            Affine::translate((150.0 / zoom, 0.0)),
        );
        let far_screen = masked(8, rect(150.0, 25.0, 163.0, 35.0), MergeMode::Screen);
        let (doc, page) = scene(vec![backdrop, screen, nested, far_group, far_screen]);
        let opts = RenderOptions {
            anti_alias,
            ..options(zoom)
        };
        let layers = doc.layers_drawn_for_page(page).expect("layers");
        let boxes = page_bounds_cache(&layers, None).expect("bounds");
        let cancel = AtomicBool::new(false);
        let index = PanIndex::new(&layers, &boxes, &doc.symbols, &cancel).expect("index");
        let visible = visible_page_rect(&opts);
        let ids = |candidates: Vec<&Shape>| candidates.iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(
            ids(index.candidates(
                visible,
                padded_mask_view(visible, opts.view.affine()),
                None,
                &layers
            )),
            [ShapeId(1), ShapeId(2), ShapeId(3)],
        );
        assert_eq!(
            ids(index.candidates(visible, None, None, &layers)),
            [ShapeId(1), ShapeId(2), ShapeId(3), ShapeId(6), ShapeId(8)],
        );
        let mut stats = BandCandidateStats::default();
        let lists = band_shapes(
            &doc.symbols,
            &layers,
            &opts,
            &BANDS,
            &boxes,
            None,
            None,
            Some(&mut stats),
        )
        .expect("not cancelled")
        .expect("candidate lists");
        assert_eq!(stats.candidate_entries, 6);
        let indexed = band_shapes(
            &doc.symbols,
            &layers,
            &opts,
            &BANDS,
            &boxes,
            None,
            Some(&index),
            None,
        )
        .expect("not cancelled")
        .expect("indexed candidates");

        let reference = without_mask_culling(|| {
            let old_boxes = page_bounds_cache(&layers, None).expect("legacy bounds");
            let old_lists = band_shapes(
                &doc.symbols,
                &layers,
                &opts,
                &BANDS,
                &old_boxes,
                None,
                None,
                None,
            )
            .expect("not cancelled")
            .expect("legacy candidates");
            assert_eq!(old_lists.iter().map(Vec::len).sum::<usize>(), 15);
            BANDS
                .into_iter()
                .zip(&old_lists)
                .map(|((_, _, start, end), old)| {
                    render_page_whole_in(
                        &doc,
                        page,
                        &band_options(&opts, start, end),
                        None,
                        Some(&old_boxes),
                        Some(old),
                    )
                    .expect("legacy pixels")
                })
                .collect::<Vec<_>>()
        });
        // Check that both blend modes actually change the painted backdrop.
        assert_ne!(reference[0].pixel(12, 12), reference[0].pixel(60, 12));
        assert_ne!(reference[1].pixel(38, 29), reference[1].pixel(60, 29));
        for (((_, _, start, end), old), (linear, indexed)) in BANDS
            .into_iter()
            .zip(&reference)
            .zip(lists.iter().zip(&indexed))
        {
            let part = band_options(&opts, start, end);
            assert_eq!(
                indexed.iter().map(|s| s.id).collect::<Vec<_>>(),
                linear.iter().map(|s| s.id).collect::<Vec<_>>(),
            );
            for candidates in [Some(linear.as_slice()), Some(indexed.as_slice()), None] {
                let actual =
                    render_page_whole_in(&doc, page, &part, None, Some(&boxes), candidates)
                        .expect("optimized pixels");
                assert_eq!(
                    actual.data(),
                    old.data(),
                    "zoom={zoom}, band={start}, aa={anti_alias}"
                );
            }
        }
    }
}

#[test]
fn a_live_preview_does_not_pass_over_a_mask_at_its_old_position() {
    let child = masked(2, Rect::new(10.0, 15.0, 30.0, 35.0), MergeMode::Screen);
    let (doc, page) = scene(vec![group(1, vec![child], Affine::translate((150.0, 0.0)))]);
    let layers = doc.layers_drawn_for_page(page).expect("layers");
    let boxes = page_bounds_cache(&layers, None).expect("bounds");
    let before = render_page_whole_in(&doc, page, &options(1.0), None, Some(&boxes), None)
        .expect("before drag");
    assert_eq!(before.pixel(20, 70).expect("pixel").alpha(), 0);
    let opts = RenderOptions {
        preview: Some(Preview {
            shapes: [ShapeId(2)].into_iter().collect(),
            transform: Affine::translate((-150.0, 0.0)),
            scene: None,
        }),
        ..options(1.0)
    };
    let after = render_page_whole_in(&doc, page, &opts, None, Some(&boxes), None).expect("preview");
    assert!(after.pixel(20, 70).expect("pixel").alpha() > 0);
}

#[test]
fn wireframe_at_low_zoom_matches_the_unbounded_mask_path() {
    let object = masked(2, Rect::new(8.0, 254.0, 384.0, 257.0), MergeMode::Screen);
    let (doc, page) = scene(vec![object]);
    let opts = RenderOptions {
        wireframe: true,
        ..options(0.125)
    };
    let layers = doc.layers_drawn_for_page(page).expect("layers");
    let boxes = page_bounds_cache(&layers, None).expect("bounds");
    for (_, _, start, end) in BANDS {
        let part = band_options(&opts, start, end);
        let old = without_mask_culling(|| {
            let old_boxes = page_bounds_cache(&layers, None).expect("legacy bounds");
            render_page_whole_in(&doc, page, &part, None, Some(&old_boxes), None)
                .expect("legacy pixels")
        });
        let actual =
            render_page_whole_in(&doc, page, &part, None, Some(&boxes), None).expect("pixels");
        assert_eq!(old.data(), actual.data(), "band at {start}");
    }
}
