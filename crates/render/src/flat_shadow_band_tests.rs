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
