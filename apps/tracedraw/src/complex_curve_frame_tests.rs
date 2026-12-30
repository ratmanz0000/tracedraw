//! Interactive frame timings for two independent extremes of path complexity.

use super::{bounds, button, frame, setup};
use egui::{pos2, vec2, Event, Modifiers, PointerButton, Pos2};
use std::time::{Duration, Instant};
use tracedraw_core::geometry::{BezPath, PathEl};
use tracedraw_core::{Color, Fill, ShapeKind};

const LONG_NODES: usize = 16_543;
const COMPOUND_SUBPATHS: usize = 548;
const SUBPATH_NODES: usize = 12;
const NO_MODS: Modifiers = Modifiers::NONE;

fn long_curve() -> BezPath {
    // A closed rosette with short cubic segments, not a polyline or thousands
    // of independent objects. Count anchors, not the Bezier control points.
    let at = |i: f64| {
        let a = i * std::f64::consts::TAU / LONG_NODES as f64;
        let r = 32.0 + 5.0 * (233.0 * a).sin();
        (105.0 + r * a.cos(), 148.0 + r * a.sin())
    };
    let mut path = BezPath::new();
    path.move_to(at(0.0));
    for i in 1..LONG_NODES {
        let i = i as f64;
        path.curve_to(at(i - 2.0 / 3.0), at(i - 1.0 / 3.0), at(i));
    }
    path.close_path();
    path
}

fn compound_curve() -> BezPath {
    let mut path = BezPath::new();
    for i in 0..COMPOUND_SUBPATHS {
        let x = 70.0 + (i % 24) as f64 * 3.0;
        let y = 115.0 + (i / 24) as f64 * 3.0;
        for k in 0..SUBPATH_NODES {
            let a = k as f64 * std::f64::consts::TAU / SUBPATH_NODES as f64;
            let p = (x + 1.2 * a.cos(), y + 1.2 * a.sin());
            if k == 0 {
                path.move_to(p);
            } else {
                path.line_to(p);
            }
        }
        path.close_path();
    }
    path
}

#[test]
fn complex_curve_fixtures_keep_separate_extremes() {
    let count = |path: BezPath| {
        let (mut starts, mut lines, mut cubics, mut closes) = (0, 0, 0, 0);
        for el in path.elements() {
            match el {
                PathEl::MoveTo(_) => starts += 1,
                PathEl::LineTo(_) => lines += 1,
                PathEl::CurveTo(..) => cubics += 1,
                PathEl::ClosePath => closes += 1,
                other => panic!("unexpected segment: {other:?}"),
            }
        }
        (starts, lines, cubics, closes)
    };
    assert_eq!(count(long_curve()), (1, 0, LONG_NODES - 1, 1));
    assert_eq!(
        count(compound_curve()),
        (
            COMPOUND_SUBPATHS,
            COMPOUND_SUBPATHS * (SUBPATH_NODES - 1),
            0,
            COMPOUND_SUBPATHS,
        ),
    );
}

#[derive(Clone, Copy, Debug)]
enum Visibility {
    Full,
    Partial,
    Offscreen,
}

impl Visibility {
    fn check(self, canvas: egui::Rect, curve: egui::Rect) {
        let full = canvas.contains_rect(curve);
        let intersects = canvas.intersects(curve);
        assert!(
            match self {
                Self::Full => full,
                Self::Partial => intersects && !full,
                Self::Offscreen => !intersects,
            },
            "expected {self:?} curve, canvas={canvas:?} curve={curve:?}",
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum Motion {
    Hover,
    Pan,
    Zoom,
}

fn report(label: &str, visibility: Visibility, motion: Motion, samples: &mut [Duration; 41]) {
    let first = samples[0];
    let steady = &mut samples[1..];
    steady.sort_unstable();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    eprintln!(
        "{label:8} {visibility:9?} {motion:5?}  first={:7.3} ms  median={:7.3} ms  p95={:7.3} ms",
        ms(first),
        ms(steady[steady.len() / 2]),
        ms(steady[steady.len() * 95 / 100 - 1]),
    );
}

/// Times CPU-side UI frames, not GPU presentation or time to sharp tiles.
/// `cargo test --release -p tracedraw --lib -- --ignored frame_times_of_complex_curves --nocapture`
#[test]
#[ignore]
fn frame_times_of_complex_curves() {
    let fixtures: [(&str, fn() -> BezPath); 2] =
        [("long", long_curve), ("compound", compound_curve)];
    for (label, fixture) in fixtures {
        for visibility in [Visibility::Full, Visibility::Partial, Visibility::Offscreen] {
            for motion in [Motion::Hover, Motion::Pan, Motion::Zoom] {
                let (ctx, mut app, placeholder) = setup();
                app.select(vec![placeholder]);
                app.delete_selection();
                let id = app
                    .new_shape(ShapeKind::Path {
                        path: fixture(),
                        closed: true,
                    })
                    .expect("curve");
                app.select(vec![id]);
                app.apply_fill(Fill::Solid(Color::rgb8(45, 85, 145)));
                app.select(Vec::new());
                // One zoom step per event, with no timing-dependent animation.
                app.settings.wheel_zooms = true;
                app.settings.smooth_zoom = false;
                app.settings.light_zoom = false;
                app.settings.pan_inertia = false;
                let curve = bounds(&app, id);
                let canvas = app.canvas_rect;
                let centre = match visibility {
                    Visibility::Full => canvas.center(),
                    Visibility::Partial => pos2(canvas.left(), canvas.center().y),
                    Visibility::Offscreen => {
                        let x = canvas.left() - (curve.width() as f32 * 2.0 + 100.0);
                        pos2(x, canvas.center().y)
                    }
                };
                app.view.zoom = 4.0;
                let page_centre = curve.center();
                app.view.origin = Pos2::ZERO;
                app.view.origin += centre - app.view.to_screen(page_centre);
                let pointer = pos2(centre.x.max(canvas.left() + 32.0), centre.y);
                for _ in 0..8 {
                    frame(&ctx, &mut app, Vec::new(), NO_MODS);
                }
                visibility.check(app.canvas_rect, app.view.rect_to_screen(curve));
                frame(&ctx, &mut app, vec![Event::PointerMoved(pointer)], NO_MODS);
                if matches!(motion, Motion::Pan) {
                    frame(
                        &ctx,
                        &mut app,
                        vec![button(pointer, true, PointerButton::Middle, NO_MODS)],
                        NO_MODS,
                    );
                }
                let mut samples = [Duration::ZERO; 41];
                for (i, elapsed) in samples.iter_mut().enumerate() {
                    let before = app.view;
                    let delta = if i % 2 == 0 { 1.0 } else { -1.0 };
                    let event = match motion {
                        Motion::Hover => Event::PointerMoved(pointer + vec2(delta * 2.0, 0.0)),
                        Motion::Pan => Event::PointerMoved(pointer + vec2(delta * 10.0, 0.0)),
                        Motion::Zoom => Event::MouseWheel {
                            source: egui::MouseWheelSource::Wheel,
                            unit: egui::MouseWheelUnit::Line,
                            delta: vec2(0.0, delta),
                            phase: egui::TouchPhase::Move,
                            modifiers: NO_MODS,
                        },
                    };
                    let start = Instant::now();
                    frame(&ctx, &mut app, vec![event], NO_MODS);
                    *elapsed = start.elapsed();
                    match motion {
                        Motion::Hover => assert_eq!(app.view.origin, before.origin),
                        Motion::Pan => assert_ne!(app.view.origin, before.origin),
                        Motion::Zoom => assert_ne!(app.view.zoom, before.zoom),
                    }
                    visibility.check(app.canvas_rect, app.view.rect_to_screen(curve));
                }
                report(label, visibility, motion, &mut samples);
            }
        }
    }
}
