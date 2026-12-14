//! Median ns per curve and emitted segments for an absolute tolerance of 0.1.
use kurbo::{PathEl, Point, flatten};
use std::{hint::black_box, time::Instant};
fn main() {
    let mut state = 49u64;
    let mut val = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        (state >> 32) as f64 / 2147483648. - 1.
    };
    for kind in ["flat-quad", "flat-cubic", "mixed", "bend", "random", "loop"] {
        let mut data = vec![PathEl::MoveTo(Point::ZERO)];
        for i in 0..2048 {
            let x = i as f64 * 10.;
            let y = if kind == "bend" || (kind == "mixed" && i % 4 == 0) {
                4.
            } else {
                0.12
            };
            let end = Point::new(x + 10., 0.);
            data.push(match kind {
                "flat-quad" => PathEl::QuadTo(Point::new(x + 5., y * val()), end),
                "random" => PathEl::CurveTo(
                    Point::new(x + 12. * val(), 6. * val()),
                    Point::new(x + 12. * val(), 6. * val()),
                    end,
                ),
                "loop" => PathEl::CurveTo(Point::new(10., 20.), Point::new(-10., 20.), Point::ZERO),
                _ => PathEl::CurveTo(
                    Point::new(x + 2., y * val()),
                    Point::new(x + 7., y * val()),
                    end,
                ),
            });
        }
        let mut samples = Vec::new();
        let mut count = 0;
        for _ in 0..13 {
            let now = Instant::now();
            for _ in 0..8 {
                count = 0;
                flatten(black_box(data.iter().copied()), 0.1, |el| {
                    black_box(el);
                    count += 1;
                });
            }
            samples.push(now.elapsed().as_nanos() as f64 / (2048. * 8.));
        }
        samples.sort_by(f64::total_cmp);
        println!("{kind} {:.2} {}", samples[6], count - 1);
    }
}
