//! A sketch of about 70 curves that cross one another (open and closed,
//! 2 to 23 nodes, 3 px outlines, ellipses and a group): the shaping
//! commands on all of it at once must answer in a moment (#7053, #7054,
//! #7055).

use crate::app::App;
use crate::ops::Shaping;
use tracedraw_core::document::ShapeKind;
use tracedraw_core::geometry::{BezPath, Point, Rect};
use tracedraw_core::{Command, ShapeId, Stroke};

/// A 3 px outline, in millimetres.
pub(crate) const THREE_PX: f64 = 3.0 * 25.4 / 96.0;

/// Small repeatable generator: the same sketch every run.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn unit(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as f64) / ((1u64 << 31) as f64)
    }
    fn between(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.unit()
    }
}

/// A smooth curve through `n` nodes that wanders over a 200 mm square.
fn wandering(rng: &mut Rng, n: usize, closed: bool) -> BezPath {
    let mut at = Point::new(rng.between(20.0, 180.0), rng.between(20.0, 180.0));
    let mut pts = vec![at];
    for _ in 1..n {
        let step = rng.between(15.0, 70.0);
        let turn = rng.between(0.0, std::f64::consts::TAU);
        at = Point::new(
            (at.x + step * turn.cos()).clamp(0.0, 200.0),
            (at.y + step * turn.sin()).clamp(0.0, 200.0),
        );
        pts.push(at);
    }
    let mut p = BezPath::new();
    p.move_to(pts[0]);
    let count = pts.len();
    let segments = if closed { count } else { count - 1 };
    for i in 0..segments {
        let get = |k: isize| {
            let k = if closed {
                k.rem_euclid(count as isize)
            } else {
                k.clamp(0, count as isize - 1)
            };
            pts[k as usize]
        };
        let (p0, p1, p2, p3) = (
            get(i as isize - 1),
            get(i as isize),
            get(i as isize + 1),
            get(i as isize + 2),
        );
        if count == 2 {
            p.line_to(p2);
            continue;
        }
        let c1 = p1 + (p2 - p0) / 6.0;
        let c2 = p2 - (p3 - p1) / 6.0;
        p.curve_to(c1, c2, p2);
    }
    if closed {
        p.close_path();
    }
    p
}

/// The sketch: 40 open curves, 20 closed ones, 6 ellipses and a group of
/// 4 curves, each with a 3 px outline and no fill. Gives the top-level
/// objects, the group last.
pub(crate) fn sketch_seeded(app: &mut App, seed: u64) -> Vec<ShapeId> {
    let mut rng = Rng(seed);
    let mut ids = Vec::new();
    let mut add = |app: &mut App, kind: ShapeKind| {
        let id = app.new_shape(kind).expect("shape");
        app.run(Command::SetFill {
            shapes: vec![id],
            fill: tracedraw_core::Fill::None,
        });
        app.run(Command::SetStroke {
            shapes: vec![id],
            stroke: Some(Stroke {
                width: THREE_PX,
                ..Stroke::default()
            }),
        });
        id
    };
    for i in 0..40 {
        let n = 2 + (i * 7) % 22;
        let path = wandering(&mut rng, n, false);
        ids.push(add(
            app,
            ShapeKind::Path {
                path,
                closed: false,
            },
        ));
    }
    for i in 0..20 {
        let n = 3 + (i * 5) % 21;
        let path = wandering(&mut rng, n, true);
        ids.push(add(app, ShapeKind::Path { path, closed: true }));
    }
    for _ in 0..6 {
        let (x, y) = (rng.between(10.0, 140.0), rng.between(10.0, 140.0));
        let (w, h) = (rng.between(20.0, 60.0), rng.between(20.0, 60.0));
        ids.push(add(
            app,
            ShapeKind::Ellipse {
                rect: Rect::new(x, y, x + w, y + h),
                arc: None,
            },
        ));
    }
    let mut grouped = Vec::new();
    for i in 0..4 {
        let path = wandering(&mut rng, 5 + i * 3, i % 2 == 0);
        grouped.push(add(
            app,
            ShapeKind::Path {
                path,
                closed: i % 2 == 0,
            },
        ));
    }
    let before: Vec<ShapeId> = ids.clone();
    app.select(grouped);
    app.group_selection();
    let group = app
        .selection
        .iter()
        .copied()
        .find(|id| !before.contains(id))
        .expect("a group");
    ids.push(group);
    ids
}

/// `work` on its own thread, given a minute: these commands went on for
/// minutes, or never came back, and a test that hangs tells nothing.
fn within_a_minute<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx.recv_timeout(std::time::Duration::from_secs(60))
        .expect("the command did not answer within a minute")
}

fn new_objects(app: &App, before: &[ShapeId]) -> Vec<tracedraw_core::document::Shape> {
    app.doc()
        .all_layers()
        .flat_map(|l| &l.shapes)
        .filter(|s| !before.contains(&s.id))
        .cloned()
        .collect()
}

/// #7053: Create Boundary of the whole sketch gives one closed object
/// round it, in a moment. The objects were welded one by one into a
/// growing area; each weld left slivers where outlines ran along each
/// other, the next cut those again, and the command never came back.
#[test]
fn create_boundary_of_the_sketch_answers() {
    for seed in [3, 7053] {
        let (made, edge) = within_a_minute(move || {
            let mut app = App::headless();
            let ids = sketch_seeded(&mut app, seed);
            let before: Vec<ShapeId> = app
                .doc()
                .all_layers()
                .flat_map(|l| &l.shapes)
                .map(|s| s.id)
                .collect();
            app.select(ids);
            app.shaping(Shaping::Boundary);
            let made = new_objects(&app, &before);
            let edge = made.first().map(|s| s.page_path());
            (made.len(), edge)
        });
        assert_eq!(made, 1, "seed {seed}");
        let edge = edge.expect("a boundary");
        let b = tracedraw_core::geometry::Shape::bounding_box(&edge);
        assert!(
            b.width() > 150.0 && b.height() > 150.0,
            "seed {seed}: {b:?}"
        );
    }
}

/// #7054: Weld of the sketch's outlines converted to objects gives one
/// object, in a moment (the same one-by-one weld as #7053).
#[test]
fn weld_of_the_outlines_converted_to_objects_answers() {
    for seed in [1, 7053] {
        let (left, area) = within_a_minute(move || {
            let mut app = App::headless();
            let ids = sketch_seeded(&mut app, seed);
            app.select(ids);
            app.convert_outline_to_object();
            // The group holds its outlines; the rest are objects of their
            // own.
            assert!(app.selection.len() > 60, "{}", app.selection.len());
            app.shaping(Shaping::Weld);
            let welded = app.selected_shapes();
            let area = welded
                .first()
                .map(|s| tracedraw_core::shaping::filled_area(&s.page_path(), s.fill_rule));
            (welded.len(), area)
        });
        assert_eq!(left, 1, "seed {seed}");
        // The 3 px bands of some 70 lines over a 200 mm square.
        let area = area.expect("a welded object");
        assert!(area > 2_000.0 && area < 40_000.0, "seed {seed}: {area}");
    }
}
