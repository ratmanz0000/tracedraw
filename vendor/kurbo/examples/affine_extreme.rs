//! Compare repeated scalar and batch transforms on the same inputs.
use kurbo::{Affine, Rect};
use std::{hint::black_box, time::Instant};
fn main() {
    let mut seed = 75u64;
    let mut val = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 11) as f64 / 4503599627370496. - 1.
    };
    for (kind, m) in [
        ("zoom", Affine::new([2., 0., 0., -2., 135., 172.])),
        ("rotate", Affine::rotate(0.7)),
        ("shear", Affine::new([-1., -3., 2., 4., 1., 2.])),
    ] {
        let items: Vec<_> = (0..32768)
            .map(|_| Rect::from_points((val() * 1e6, val() * 1e6), (val() * 1e6, val() * 1e6)))
            .collect();
        let mut out = items.clone();
        m.transform_rect_bboxes(&mut out);
        for (&r, &v) in items.iter().zip(&out) {
            assert_eq!(m.transform_rect_bbox(r), v);
        }
        for batch in [false, true] {
            let mut samples = Vec::new();
            for _ in 0..41 {
                out.copy_from_slice(&items);
                let matrix = black_box(m);
                let now = Instant::now();
                if batch {
                    matrix.transform_rect_bboxes(&mut out);
                } else {
                    for r in &mut out {
                        *r = matrix.transform_rect_bbox(*r);
                    }
                }
                black_box(&out);
                samples.push(now.elapsed().as_nanos() as f64 / items.len() as f64);
            }
            samples.sort_by(f64::total_cmp);
            println!("{kind} batch={batch} {:.3}", samples[20]);
        }
    }
}
