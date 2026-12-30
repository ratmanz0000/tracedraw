//! Opt-in deterministic navigation trace for desktop regression runs.
//! TRACEDRAW_PAN_BENCH=mirror,park,scale,steps plus TRACEDRAW_EDGE_TRACE.
//! Keep camera jumps and ordinary motion distinguishable in the trace.

use crate::view::View;
use egui::{Context, Rect};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Route {
    mirror: usize,
    park: usize,
    zoom: f32,
    steps: usize,
}

fn parse(value: &str) -> Option<Route> {
    let mut it = value.split(',');
    let mirror = it.next()?.parse::<usize>().ok()?;
    let park = it.next()?.parse::<usize>().ok()?;
    let zoom = it.next()?.parse::<u16>().ok()?;
    let steps = it.next()?.parse::<usize>().ok()?;
    (it.next().is_none() && mirror <= 3 && park <= 43
        && (1..=256).contains(&zoom) && (4..=224).contains(&steps))
        .then_some(Route { mirror, park, zoom: f32::from(zoom), steps })
}

fn route() -> Option<&'static Route> {
    static CONFIG: OnceLock<Option<Route>> = OnceLock::new();
    CONFIG.get_or_init(|| {
        if !crate::raster::edge_trace_enabled() { return None; }
        parse(&std::env::var("TRACEDRAW_PAN_BENCH").ok()?)
    }).as_ref()
}

pub(crate) fn enabled() -> bool { route().is_some() }

impl Route {
    fn position(&self, pass: usize, step: usize) -> (f32, f32) {
        let (path, t) = if pass == 1 && step >= self.steps + 44 - self.park {
            (2, 0.)
        } else {
            (pass, step.min(self.steps) as f32 / self.steps as f32)
        };
        let flip = |reverse: bool| if reverse { 1. - t } else { t };
        (flip((path % 2 == 1) ^ (self.mirror & 1 != 0)),
         flip(matches!(path, 1 | 2) ^ (self.mirror & 2 != 0)))
    }
}

pub(crate) fn drive(ctx: &Context, rect: Rect, page: tracedraw_core::geometry::Rect, view: &mut View) {
    let Some(r) = route() else { return };
    if rect.width() < 2900. { return; }
    static FRAME: AtomicUsize = AtomicUsize::new(0);
    let i = FRAME.fetch_add(1, Ordering::Relaxed);
    let span = r.steps + 44;
    let end = 420 + 4 * span;
    if i == end { eprintln!("PAN_DONE"); }
    if i >= end { return; }
    ctx.request_repaint();
    if i < 300 { return; }
    let pass = i.saturating_sub(420) / span;
    let step = i.saturating_sub(420) % span;
    let (x, y) = r.position(pass, step);
    let z = r.zoom;
    let w = (page.width() as f32 * z - rect.width()).max(0.);
    let h = (page.height() as f32 * z - rect.height()).max(0.);
    view.zoom = z;
    view.origin = rect.min + egui::vec2(-page.x0 as f32 * z - w * x, page.y1 as f32 * z - h * y);
    // For dark, opaque regression fixtures only. Read the actual framebuffer,
    // including atlas UVs and clipping. Never retain the image. Readback is
    // deliberately opt-in and must not be used for frame-time comparisons.
    static SOLID: OnceLock<bool> = OnceLock::new();
    if *SOLID.get_or_init(|| std::env::var_os("TRACEDRAW_PAN_TEST_SOLID").is_some())
        && i >= 420 && step <= r.steps
    {
        let sample = rect.intersect(view.rect_to_screen(page)).shrink(12.);
        let ppp = ctx.pixels_per_point();
        ctx.request_screenshot(move |image| {
            let [width, height] = image.resolution();
            let mut white = 0usize;
            let mut dark = 0usize;
            let mut blue = 0usize;
            let mut count = 0usize;
            if sample.is_positive() {
                let bottom = ((sample.bottom() * ppp) as usize).min(height);
                let right = ((sample.right() * ppp) as usize).min(width);
                for row in ((sample.top() * ppp) as usize..bottom).step_by(4) {
                    for col in ((sample.left() * ppp) as usize..right).step_by(4) {
                        let Some(c) = image.pixels().get(row * width + col) else { continue };
                        white += usize::from(c.r().min(c.g()).min(c.b()) >= 240);
                        dark += usize::from(c.r().max(c.g()).max(c.b()) < 10);
                        blue += usize::from(c.b() > 95 && c.r() < 100 && c.b() > c.r());
                        count += 1;
                    }
                }
            }
            eprintln!("PAN_SOLID {i} {count} {white} {dark} {blue}");
        });
    }
    let direction = pass ^ match r.mirror { 1 => 3, 2 => 2, 3 => 1, _ => 0 };
    eprintln!("PAN_CAMERA {i} {z} {pass} {step} {w} {h} {} {} {direction} {x} {y}", rect.width(), rect.height());
}

#[test]
fn benchmark_keeps_jump_outside_movement_and_rejects_bad_inputs() {
    for invalid in ["", "0,44,64,56", "1,0,1,0", "0,0,64,56,x", "4,1,1,4"] {
        assert!(parse(invalid).is_none());
    }
    for mirror in 0..4 {
        let r = parse(&format!("{mirror},43,64,56")).unwrap();
        assert_eq!(r.position(1, 57), r.position(2, 0));
        assert_eq!(r.position(0, 56), r.position(1, 0));
        assert_eq!(r.position(2, 56), r.position(3, 0));
        for p in 0..4 {
            for k in 1..=56 {
                let a = r.position(p, k - 1);
                let b = r.position(p, k);
                for d in [(a.0 - b.0).abs(), (a.1 - b.1).abs()] {
                    assert!((56. * d - 1.).abs() < 0.0001);
                }
            }
        }
    }
}
