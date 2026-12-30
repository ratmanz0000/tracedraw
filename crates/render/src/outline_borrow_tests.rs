//! Pixel equivalence when outlining with the original path by reference.

use super::{FORCE_CLONED_OUTLINE_PATH, RenderOptions, ViewTransform, render_page_whole_in};
use tracedraw_core::geometry::{Affine, Size};
use tracedraw_core::style::arrowhead_stroke_path;
use tracedraw_core::{
    Arrowhead, BezPath, Color, Document, Fill, LineCap, LineJoin, Shape, ShapeId, ShapeKind, Stroke,
};

fn with_cloned_outline_path<T>(draw: impl FnOnce() -> T) -> T {
    struct Restore<'a>(&'a std::cell::Cell<bool>, bool);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }
    FORCE_CLONED_OUTLINE_PATH.with(|flag| {
        let _restore = Restore(flag, flag.replace(true));
        draw()
    })
}

fn check_outline(gradient: bool, arrowheads: bool) {
    let mut path = BezPath::new();
    path.move_to((6.375, 9.125));
    path.curve_to((11.75, 50.625), (40.125, 17.375), (47.75, 60.25));
    path.line_to((68.5, 67.875));

    let mut shape = Shape::new(
        ShapeId(1),
        ShapeKind::Path {
            path,
            closed: false,
        },
    );
    shape.fill = Fill::None;
    shape.transform = Affine::translate((0.25, -0.375));
    let mut stroke = Stroke::new(Color::rgb8(41, 133, 213), 2.375);
    stroke.cap = LineCap::Round;
    stroke.join = LineJoin::Round;
    if gradient {
        stroke.fill = Some(Box::new(Fill::linear(
            Color::rgb8(196, 32, 87),
            Color::rgb8(18, 199, 82),
            29.0,
        )));
    }
    if arrowheads {
        stroke.start_arrow = Arrowhead::Arrow;
        stroke.end_arrow = Arrowhead::Circle;
    }
    assert_eq!(
        arrowhead_stroke_path(&shape.page_path(), &stroke).is_some(),
        arrowheads,
        "exercise both the original path and the cut-path fallback"
    );
    shape.stroke = Some(stroke);

    let mut doc = Document::new("Outline path", Size::new(80.0, 80.0));
    let page = doc.pages[0].id;
    doc.pages[0].layers[0].shapes = vec![shape].into();

    for anti_alias in [false, true] {
        for (start, end) in [(0, 80), (0, 40), (40, 80)] {
            let opts = RenderOptions {
                width: 80,
                height: end - start,
                view: ViewTransform {
                    zoom: 1.0625,
                    origin_x: 0.375,
                    origin_y: 79.75 - f64::from(start),
                    stretch_y: 1.0,
                },
                anti_alias,
                ..Default::default()
            };
            let draw = || {
                render_page_whole_in(&doc, page, &opts, None, None, None).expect("outline rendered")
            };
            let old = with_cloned_outline_path(draw);
            let new = draw();
            assert!(
                new.pixels().iter().any(|p| p.alpha() > 0),
                "the outline reaches the view at rows {start}..{end}"
            );
            assert_eq!(
                new.data(),
                old.data(),
                "different outline at rows {start}..{end}, anti_alias={anti_alias}"
            );
        }
    }
}

#[test]
fn borrowing_ordinary_and_arrowhead_outline_paths_keeps_pixels() {
    check_outline(false, false);
    check_outline(false, true);
}

#[test]
fn borrowing_filled_outline_paths_keeps_pixels() {
    check_outline(true, false);
    check_outline(true, true);
}
