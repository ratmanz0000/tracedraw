//! Check curve-to-polyline distance on densely sampled synthetic curves.
use kurbo::{CubicBez, ParamCurve, PathEl, Point, QuadBez, flatten};
fn main() {
    let mut state = 97u64;
    let mut val = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        (state >> 32) as f64 / 2147483648. - 1.
    };
    for kind in ["quad", "cubic", "boundary", "bent"] {
        let mut worst = 0f64;
        let mut over = 0;
        let mut count = 0;
        let mut check = 0u64;
        for i in 0..4096 {
            let a = Point::new(val() * 100., val() * 100.);
            let theta = val() * std::f64::consts::PI;
            let (s, c) = theta.sin_cos();
            let p = |x: f64, y: f64| Point::new(a.x + x * c - y * s, a.y + x * s + y * c);
            let d = p(10., 0.);
            let h = match kind {
                "quad" => 0.19999,
                "boundary" => 0.1333333,
                "bent" => 3.,
                _ => 0.12,
            };
            let b = p(2., if kind == "boundary" { h } else { h * val() });
            let q = p(7., if kind == "boundary" { h } else { h * val() });
            let quad = kind == "quad";
            let el = if quad {
                PathEl::QuadTo(b, d)
            } else {
                PathEl::CurveTo(b, q, d)
            };
            let mut path = Vec::new();
            flatten([PathEl::MoveTo(a), el], 0.1, |e| match e {
                PathEl::MoveTo(p) | PathEl::LineTo(p) => path.push(p),
                _ => unreachable!(),
            });
            assert_eq!(path.last(), Some(&d));
            count += path.len() - 1;
            let mut max = 0f64;
            for j in 0..=256 {
                let t = f64::from(j) / 256.;
                let v = if quad {
                    QuadBez::new(a, b, d).eval(t)
                } else {
                    CubicBez::new(a, b, q, d).eval(t)
                };
                let mut best = f64::INFINITY;
                for w in path.windows(2) {
                    let u = w[1] - w[0];
                    let t = if u.hypot2() == 0. {
                        0.
                    } else {
                        ((v - w[0]).dot(u) / u.hypot2()).clamp(0., 1.)
                    };
                    best = best.min((v - (w[0] + u * t)).hypot2());
                }
                max = max.max(best.sqrt());
            }
            worst = worst.max(max);
            if max > 0.1 + 1e-10 {
                over += 1;
                check = check.rotate_left(7) ^ i ^ max.to_bits();
            }
        }
        println!("{kind} {count} {worst:.10} {over} {check:x}");
    }
}
