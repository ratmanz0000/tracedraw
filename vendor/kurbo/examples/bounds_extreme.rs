use kurbo::{BezPath, ParamCurveExtrema, Rect, Shape};
use std::{hint::black_box, time::Instant};
fn path(kind: usize, n: usize, mut x: u64) -> BezPath {
    let mut next = || {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        (x >> 32) as f64 / 4294967296.0 * 2000. - 1000.
    };
    let mut p = BezPath::new();
    p.move_to((0., 0.));
    for i in 0..n {
        let t = i as f64;
        match kind {
            0 => p.line_to((next(), next())),
            1 => p.quad_to((next(), next()), (next(), next())),
            2 => p.curve_to((next(), next()), (next(), next()), (next(), next())),
            3 => p.curve_to((t + 0.2, next()), (t + 0.8, next()), (t + 1., next())),
            4 => p.curve_to((t + 0.2, t + 0.1), (t + 0.6, t + 0.8), (t + 1., t + 1.)),
            _ => p.curve_to((t + 2., t - 3.), (t - 2., t + 5.), (t + 1., t + 1.)),
        }
    }
    p
}
fn main() {
    for seed in 0..10000 {
        let p = path(seed % 6, seed % 64 + 1, seed as u64);
        let r = p
            .segments()
            .map(|s| ParamCurveExtrema::bounding_box(&s))
            .reduce(|a: Rect, b| a.union(b))
            .unwrap();
        assert_eq!(p.bounding_box(), r);
    }
    for (k, label) in [
        "line", "quad", "cubic", "wave", "monotone", "outward", "short",
    ]
    .iter()
    .enumerate()
    {
        let n = if k == 6 { 4 } else { 2048 };
        let p = path(if k == 6 { 2 } else { k }, n, 431);
        let mut samples = Vec::new();
        for _ in 0..9 {
            let start = Instant::now();
            for _ in 0..262144 / n {
                black_box(black_box(&p).bounding_box());
            }
            samples.push(start.elapsed().as_nanos() as f64 / 262144.);
        }
        samples.sort_by(f64::total_cmp);
        println!("{label} {:.2}", samples[4]);
    }
}
