//! Median nanoseconds per cubic segment. Run with --release.
use kurbo::{CubicBez, Line, PathSeg};
use std::{hint::black_box, time::Instant};
fn main() {
    let mut state = 19u64;
    let mut val = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        (state >> 32) as f64 / 2147483648. - 1.
    };
    for kind in ["far", "near", "mixed", "hits", "tangent", "random"] {
        let mut check = 0u64;
        let mut hits = 0;
        let data: Vec<_> = (0..8192)
            .map(|i| {
                let y = match kind {
                    "far" => 100.,
                    "near" => 1.01,
                    "mixed" if i % 5 != 0 => 3.,
                    _ => 0.,
                };
                let mut ys = [y + val(), y + val(), y + val(), y + val()];
                if kind == "hits" {
                    ys[0] = -1.;
                    ys[3] = 1.;
                }
                if kind == "tangent" {
                    ys = [3., -1., -1., 3.];
                }
                let line = if kind == "random" {
                    Line::new((-1., val()), (2., val()))
                } else {
                    Line::new((-1., 0.), (2., 0.))
                };
                let s = PathSeg::Cubic(CubicBez::new(
                    (0., ys[0]),
                    (0.2, ys[1]),
                    (0.8, ys[2]),
                    (1., ys[3]),
                ));
                for hit in s.intersect_line(line) {
                    hits += 1;
                    check = check.rotate_left(13) ^ hit.line_t.to_bits() ^ hit.segment_t.to_bits();
                }
                (s, line)
            })
            .collect();
        let mut samples = Vec::new();
        for _ in 0..13 {
            let now = Instant::now();
            for _ in 0..16 {
                for (s, l) in black_box(data.as_slice()) {
                    black_box(s.intersect_line(*l));
                }
            }
            samples.push(now.elapsed().as_nanos() as f64 / (16 * data.len()) as f64);
        }
        samples.sort_by(f64::total_cmp);
        println!("{kind} {:.2} {hits} {check:x}", samples[6]);
    }
}
