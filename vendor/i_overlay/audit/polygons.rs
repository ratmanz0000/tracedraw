use super::*;
use i_overlay::core::{fill_rule::FillRule, overlay_rule::OverlayRule};
fn apply<I: OverlayInt>(a: &Ring, b: &Ring, m: usize, op: OverlayRule, f: FillRule) -> Shapes {
    FloatOverlay::<[f64; 2], I>::from_subj_and_clip_custom(a, b, Default::default(), MODES[m % 4].1)
        .overlay(op, f)
}
fn check(a: &Ring, b: &Ring, m: usize, op: OverlayRule, f: FillRule) -> Shapes {
    if m < 4 {
        apply::<i32>(a, b, m, op, f)
    } else {
        apply::<i64>(a, b, m, op, f)
    }
}
fn same(out: &Shapes, expected: &[Ring]) -> bool {
    out.len() == expected.len()
        && expected.iter().all(|r| {
            out.iter()
                .any(|s| s.len() == 1 && s[0].len() == r.len() && r.iter().all(|p| s[0].contains(p)))
        })
}
#[derive(Default, Clone, Copy)]
struct Stats {
    wrong: usize,
    sum: f64,
    max: f64,
}
pub fn audit() {
    let speed = std::env::args().nth(1).as_deref() == Some("polygon-speed");
    let mut rng = Rng(947);
    if speed {
        println!("case,engine,count,median_ms");
    } else {
        println!("case,requested,engine,cases,failures,mean_abs_x,max_abs_x");
    }
    for kind in ["bow", "gap", "rational"] {
        let mut stats = [[Stats::default(); 8]; 5];
        let mut batch = Vec::new();
        for i in 0..100000 {
            let j = i % 5;
            let x = rng.next(10000) as f64;
            let y = rng.next(10000) as f64;
            let w = 1. + rng.next(5000) as f64;
            let h = 1. + rng.next(5000) as f64;
            let span = [1000., 100000., 1e6, 1e7, 1e8][j];
            let (a, b, op, f, expected, target) = match kind {
                "bow" => {
                    let a = vec![[x, y], [x + 2. * w, y + 2. * h], [x, y + 2. * h], [x + 2. * w, y]];
                    let c = [x + w, y + h];
                    let top = vec![a[1], a[2], c];
                    let bottom = vec![a[0], a[3], c];
                    let f = [EvenOdd, NonZero, Positive, Negative][i % 4];
                    let e = match f {
                        Positive => vec![top],
                        Negative => vec![bottom],
                        _ => vec![top, bottom],
                    };
                    (a, rect(0., 0., 1., 1.), Subject, f, e, 0.)
                }
                "gap" => {
                    let end = 10. + (rng.next(1000000) as f64) / 1048576.;
                    let gap = if i % 2 == 0 { 0.001 } else { 0.01 };
                    (
                        rect(0., 0., end, 1.),
                        rect(end + gap, 0., span - end - gap, 1.),
                        Union,
                        NonZero,
                        vec![],
                        0.,
                    )
                }
                _ => {
                    // The upper envelope of the intersection switches at x = span*h/(h+w).
                    let a = vec![[0., 0.], [span, 0.], [span, w]];
                    let b = vec![[0., 0.], [span, 0.], [0., h]];
                    (a, b, Intersect, NonZero, vec![], span * h / (h + w))
                }
            };
            if speed {
                batch.push((a, b, op, f));
                continue;
            }
            for m in 0..8 {
                let s = check(&a, &b, m, op, f);
                let z = &mut stats[if kind == "bow" { 0 } else { j }][m];
                let ok = match kind {
                    "bow" => same(&s, &expected),
                    "gap" => s.len() == 2 && s.iter().all(|p| p.len() == 1 && p[0].len() == 4),
                    _ => {
                        if s.len() != 1 || s[0].len() != 1 || s[0][0].len() != 3 {
                            false
                        } else {
                            let p = s[0][0].iter().max_by(|a, b| a[1].total_cmp(&b[1])).unwrap();
                            let err = (p[0] - target).abs();
                            z.sum += err;
                            z.max = z.max.max(err);
                            p[1] > 0. && p[0] > 0. && p[0] < span
                        }
                    }
                };
                if !ok {
                    if z.wrong == 0 {
                        eprintln!("{kind} mode={m} a={a:?} b={b:?} result={s:?}");
                    }
                    z.wrong += 1;
                }
            }
        }
        if speed {
            for m in [3, 7] {
                let ms = median(|| {
                    for (a, b, op, f) in &batch {
                        std::hint::black_box(check(a, b, m, *op, *f));
                    }
                });
                println!("{kind},i{},100000,{ms:.5}", if m < 4 { 32 } else { 64 });
            }
            continue;
        }
        for (j, row) in stats.iter().enumerate() {
            if kind == "bow" && j > 0 {
                break;
            }
            for (m, z) in row.iter().enumerate() {
                let n = if kind == "bow" { 100000 } else { 20000 };
                let span = [1000, 100000, 1000000, 10000000, 100000000][j];
                let label = if kind == "bow" {
                    kind.to_owned()
                } else {
                    format!("{kind}_{span}")
                };
                println!(
                    "{label},{},i{},{n},{},{:.12e},{:.12e}",
                    MODES[m % 4].0,
                    if m < 4 { 32 } else { 64 },
                    z.wrong,
                    z.sum / (n - z.wrong) as f64,
                    z.max
                );
            }
        }
    }
}
