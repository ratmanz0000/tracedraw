//! Median nanoseconds per nearest-point query.
use kurbo::{CubicBez, ParamCurveNearest, Point};
use std::{hint::black_box, time::Instant};
fn main() {
    let mut state = 19u64;
    let mut val = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        (state >> 32) as f64 / 2147483648. - 1.
    };
    for kind in ["outside", "inside", "mixed", "random", "loop"] {
        let data: Vec<_> = (0..4096)
            .map(|i| {
                let x = match kind {
                    "outside" => {
                        if i % 2 == 0 {
                            -2.
                        } else {
                            3.
                        }
                    }
                    "inside" => 0.5 + 0.2 * val(),
                    "mixed" => 0.5 + 2. * val(),
                    _ => val(),
                };
                let c = match kind {
                    "random" => CubicBez::new(
                        (val(), val()),
                        (val(), val()),
                        (val(), val()),
                        (val(), val()),
                    ),
                    "loop" => CubicBez::new((0., 0.), (1., 2.), (-1., 2.), (0., 0.)),
                    _ => CubicBez::new((0., 0.), (0.3, 0.2 * val()), (0.7, 0.2 * val()), (1., 0.)),
                };
                (c, Point::new(x, val()))
            })
            .collect();
        let mut samples = Vec::new();
        for _ in 0..11 {
            let now = Instant::now();
            for _ in 0..4 {
                for (s, p) in black_box(data.as_slice()) {
                    black_box(s.nearest(*p, 1e-9));
                }
            }
            samples.push(now.elapsed().as_nanos() as f64 / (4 * data.len()) as f64);
        }
        samples.sort_by(f64::total_cmp);
        println!("{kind} {:.2}", samples[5]);
    }
}
