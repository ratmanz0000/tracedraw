//! Median nanoseconds per point and preprocessing time for repeated winding queries.
use kurbo::{BezPath, Point, Shape};
use std::{hint::black_box, time::Instant};
fn main() {
    for (kind, n) in [
        ("small", 8),
        ("lines", 512),
        ("quad", 512),
        ("cubic", 512),
        ("crossing", 128),
        ("large", 4096),
    ] {
        let mut path = BezPath::new();
        path.move_to((100., 0.));
        for i in 1..=n {
            let angle = |j: f64| std::f64::consts::TAU * j / f64::from(n);
            let pt = |j: f64, r: f64| Point::new(r * angle(j).cos(), r * angle(j).sin());
            let t = f64::from(i);
            let end = pt(t, 100.);
            match kind {
                "lines" => path.line_to(end),
                "quad" => path.quad_to(pt(t - 0.5, 103.), end),
                "crossing" => path.curve_to(pt(t - 0.7, -180.), pt(t - 0.3, 180.), end),
                _ => path.curve_to(pt(t - 0.7, 101.), pt(t - 0.3, 99.), end),
            }
        }
        path.close_path();
        let pts: Vec<_> = (0..128)
            .map(|i| {
                Point::new(
                    f64::from((i * 53) % 223) - 111.,
                    f64::from((i * 73) % 213) - 106.,
                )
            })
            .collect();
        let mut times = Vec::new();
        for _ in 0..9 {
            let start = Instant::now();
            for p in &pts {
                black_box(black_box(&path).winding(*p));
            }
            times.push(start.elapsed().as_nanos() as f64 / 128.);
        }
        times.sort_by(f64::total_cmp);
        print!("{kind} {:.1}", times[4]);
        // PREP
        let mut build = Vec::new();
        for _ in 0..11 {
            let now = Instant::now();
            let f = black_box(&path).prepare_winding();
            build.push(now.elapsed().as_nanos());
            drop(black_box(f));
        }
        build.sort();
        let f = path.prepare_winding();
        for p in &pts {
            assert_eq!(path.winding(*p), f(*p));
        }
        times.clear();
        for _ in 0..9 {
            let start = Instant::now();
            for _ in 0..8 {
                for p in &pts {
                    black_box(f(black_box(*p)));
                }
            }
            times.push(start.elapsed().as_nanos() as f64 / 1024.);
        }
        times.sort_by(f64::total_cmp);
        print!(" {:.1} {}", times[4], build[5]);
        // END
        println!();
    }
}
