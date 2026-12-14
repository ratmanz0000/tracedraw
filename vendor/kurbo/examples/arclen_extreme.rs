//! Time cubic arc length and compare against independent adaptive Simpson integration.
use kurbo::{CubicBez, ParamCurveArclen};
use std::{hint::black_box, time::Instant};
fn reference(c: CubicBez) -> f64 {
    let a = c.p1 - c.p0;
    let b = c.p2 - c.p1;
    let d = c.p3 - c.p2;
    let speed = |t: f64| {
        let u = 1. - t;
        let v = a * (u * u) + b * (2. * t * u) + d * (t * t);
        3. * v.x.hypot(v.y)
    };
    fn refine(f: &impl Fn(f64) -> f64, x: f64, h: f64, ys: [f64; 3], tol: f64, depth: u8) -> f64 {
        let [a, b, c] = ys;
        let d = f(x + h * 0.25);
        let e = f(x + h * 0.75);
        let whole = h * (a + 4. * b + c) / 6.;
        let halves = h * (a + 4. * d + 2. * b + 4. * e + c) / 12.;
        let diff = halves - whole;
        if depth == 0 || diff.abs() <= 15. * tol {
            return halves + diff / 15.;
        }
        refine(f, x, h / 2., [a, d, b], tol / 2., depth - 1)
            + refine(f, x + h / 2., h / 2., [b, e, c], tol / 2., depth - 1)
    }
    (0..16)
        .map(|i| {
            let x = f64::from(i) / 16.;
            refine(
                &speed,
                x,
                1. / 16.,
                [speed(x), speed(x + 1. / 32.), speed(x + 1. / 16.)],
                1e-12,
                30,
            )
        })
        .sum()
}
fn main() {
    let mut seed = 42u64;
    let mut v = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 32) as f64 / 2147483648. - 1.
    };
    for kind in [
        "straight", "flat", "arc", "random", "loop", "reverse", "cusp",
    ] {
        let curves: Vec<_> = (0..512)
            .map(|_| {
                let r = 100. + v() * 10.;
                let p = (0., 0.);
                let end = (r, 0.);
                match kind {
                    "straight" => CubicBez::new(p, (r * 0.25, 0.), (r * 0.8, 0.), end),
                    "flat" => {
                        CubicBez::new(p, (r * 0.25, v() * 0.001), (r * 0.8, v() * 0.001), end)
                    }
                    "arc" => CubicBez::new(p, (0., r), (r, r), end),
                    "loop" => CubicBez::new(p, (r, r), (-r, r), p),
                    "reverse" => CubicBez::new(p, (r, 0.), (-r, 0.), end),
                    "cusp" => CubicBez::new(p, (r, r), (0., r), end),
                    _ => CubicBez::new(p, (v() * r, v() * r), (v() * r, v() * r), end),
                }
            })
            .collect();
        let refs: Vec<_> = curves.iter().copied().map(reference).collect();
        for tol in [1e-4, 1e-8] {
            let mut times = Vec::new();
            for _ in 0..9 {
                let now = Instant::now();
                for _ in 0..4 {
                    for c in black_box(curves.as_slice()) {
                        black_box(c.arclen(black_box(tol)));
                    }
                }
                times.push(now.elapsed().as_nanos() as f64 / 2048.);
            }
            times.sort_by(f64::total_cmp);
            let mut worst = 0f64;
            let mut bad = 0;
            for (c, r) in curves.iter().zip(&refs) {
                let error = (c.arclen(tol) - r).abs();
                assert!(error.is_finite());
                worst = worst.max(error);
                if error > tol {
                    bad += 1;
                }
            }
            println!("{kind} {tol:e} {:.2} {worst:.3e} {bad}", times[4]);
        }
    }
}
