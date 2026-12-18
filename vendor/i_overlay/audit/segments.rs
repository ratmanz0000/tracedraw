use super::Rng;
use crate::geom::x_segment::XSegment;
use i_float::int::point::IntPoint;
#[allow(dead_code)]
mod cross_solver {
    include!("../src/split/cross_solver.rs");
}
use cross_solver::{CrossSolver, CrossType};

type P = [i128; 2];
fn sub(a: P, b: P) -> P {
    [a[0] - b[0], a[1] - b[1]]
}
fn det(a: P, b: P) -> i128 {
    a[0] * b[1] - a[1] * b[0]
}
#[derive(Debug, PartialEq, Eq)]
enum Hit {
    None,
    Overlap(u8),
    Point(P),
}
// Rational coordinates with a shared positive denominator. Inputs are bounded by 2^29.
fn oracle([a, b, c, d]: [P; 4]) -> (Hit, i128) {
    let u = sub(b, a);
    let v = sub(d, c);
    let w = sub(c, a);
    let den = det(u, v);
    let t = det(w, v);
    let s = det(w, u);
    if den == 0 {
        if s != 0 {
            return (Hit::None, 1);
        }
        let mut mask = 0;
        for (i, (p, l, r)) in [(a, c, d), (b, c, d), (c, a, b), (d, a, b)]
            .into_iter()
            .enumerate()
        {
            if l < p && p < r {
                mask |= 1 << i;
            }
        }
        return (Hit::Overlap(mask), 1);
    }
    let inside = |k: i128| (0..=den.abs()).contains(&(k * den.signum()));
    // Shared endpoints do not require a split.
    if !inside(t) || !inside(s) || ((t == 0 || t == den) && (s == 0 || s == den)) {
        return (Hit::None, 1);
    }
    (
        Hit::Point([0, 1].map(|i| (a[i] * den + t * u[i]) * den.signum())),
        den.abs(),
    )
}
macro_rules! kernel {
    ($q:expr,$i:ty) => {
        kernel!($q, $i, 1)
    };
    ($q:expr,$i:ty,$radius:expr) => {{
        let [a, b, c, d] = $q.map(|[x, y]| IntPoint::<$i>::new(x as $i, y as $i));
        let x = XSegment { a, b };
        let y = XSegment { a: c, b: d };
        match CrossSolver::<$i>::cross(&x, &y, $radius) {
            None => Hit::None,
            Some(r) => match r.cross_type {
                CrossType::Overlay => Hit::Overlap(CrossSolver::<$i>::collinear(&x, &y)),
                _ => Hit::Point([r.point.x as i128, r.point.y as i128]),
            },
        }
    }};
}
pub fn audit() {
    let speed = std::env::args().nth(1).as_deref() == Some("kernel-speed");
    let mut rng = Rng(7041);
    if speed {
        println!("case,engine,count,median_ms");
    } else {
        println!(
            "family,pairs,points,classification_errors_i32,classification_errors_i64,engine_diffs,non_nearest_i32,non_nearest_i64,max_error_i32,max_error_i64,swap_changes_i32,swap_changes_i64"
        );
    }
    for (family, n) in [
        ("random", 1000000),
        ("shallow", 1000000),
        ("collinear", 100000),
        ("touch", 100000),
        ("horizontal", 100000),
        ("vertical", 100000),
    ] {
        let mut bad = [0; 2];
        let mut diffs = 0;
        let mut off = [0; 2];
        let mut max = [0f64; 2];
        let mut points = 0;
        let mut swapped = [0; 2];
        let mut raw_off = [0; 2];
        let mut batch = Vec::new();
        for _ in 0..n {
            let mut r = |m| rng.next(m) as i128;
            let mut q = match family {
                "random" => std::array::from_fn(|_| [r(1000000000) - 500000000, r(1000000000) - 500000000]),
                "shallow" => {
                    let x = 100000000 + r(400000000);
                    let y = r(1000000);
                    [[0, 0], [x, y], [0, r(100) + 1], [x, y - 1 - r(100)]]
                }
                "collinear" => {
                    let x = r(250) - 100;
                    let y = x + 1 + r(150);
                    [0, 100, x, y].map(|v| [v, 3 * v + 7])
                }
                "touch" => {
                    let x = 1 + r(99);
                    [[0, 0], [100, 100], [x, x], [x, x + 1 + r(100)]]
                }
                _ => [
                    [0, 0],
                    [10000, 0],
                    [r(10000), -1 - r(999)],
                    [r(10000), 1 + r(999)],
                ],
            };
            if family == "vertical" {
                q = q.map(|[x, y]| [y, x]);
            }
            for pair in q.chunks_exact_mut(2) {
                pair.sort();
                assert_ne!(pair[0], pair[1]);
            }
            if speed {
                batch.push(q.map(|p| p.map(|x| x as i32)));
                continue;
            }
            let (expected, den) = oracle(q);
            let got = [kernel!(q, i32), kernel!(q, i64)];
            if matches!(expected, Hit::Point(_)) {
                let rev = [q[2], q[3], q[0], q[1]];
                swapped[0] += usize::from(got[0] != kernel!(rev, i32));
                swapped[1] += usize::from(got[1] != kernel!(rev, i64));
            }
            diffs += usize::from(got[0] != got[1]);
            points += usize::from(matches!(expected, Hit::Point(_)));
            for (i, h) in got.iter().enumerate() {
                match (&expected, h) {
                    (Hit::Point(p), Hit::Point(g)) => {
                        let e = (p[0] - g[0] * den).abs().max((p[1] - g[1] * den).abs());
                        max[i] = max[i].max(e as f64 / den as f64);
                        if 2 * e > den {
                            let unsnapped = if i == 0 {
                                kernel!(q, i32, 0)
                            } else {
                                kernel!(q, i64, 0)
                            };
                            if let Hit::Point(u) = unsnapped {
                                let raw_e = (p[0] - u[0] * den).abs().max((p[1] - u[1] * den).abs());
                                raw_off[i] += usize::from(2 * raw_e > den);
                            }
                            if off[i] == 0 && i == 0 {
                                eprintln!("{family}: {q:?} exact={p:?}/{den} actual={g:?}");
                            }
                            off[i] += 1;
                        }
                    }
                    _ if h != &expected => bad[i] += 1,
                    _ => {}
                }
            }
        }
        if speed {
            for wide in [false, true] {
                let ms = super::median(|| {
                    if wide {
                        for &q in &batch {
                            std::hint::black_box(kernel!(q, i64));
                        }
                    } else {
                        for &q in &batch {
                            std::hint::black_box(kernel!(q, i32));
                        }
                    }
                });
                println!("{family},i{},{n},{ms:.5}", if wide { 64 } else { 32 });
            }
            continue;
        }
        eprintln!("{family} beyond half a step even without snapping: {raw_off:?}");
        println!(
            "{family},{n},{points},{},{},{diffs},{},{},{:.9},{:.9},{},{}",
            bad[0], bad[1], off[0], off[1], max[0], max[1], swapped[0], swapped[1]
        );
    }
}
