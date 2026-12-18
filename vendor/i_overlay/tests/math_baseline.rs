use i_overlay::{
    core::{fill_rule::FillRule::*, overlay_rule::OverlayRule::*},
    float::single::SingleFloatOverlay,
};
type Ring = Vec<[f64; 2]>;

#[test]
fn tilted_groups_near_integer_limits_match_list() {
    use i_overlay::core::{integer::OverlayInt, overlay::Overlay, solver::Solver};
    use i_overlay::i_float::int::point::IntPoint;

    fn check<I: OverlayInt + TryFrom<i64> + std::fmt::Debug>(limit: i64) {
        for sign in [-1, 1] {
            let diamond = |x: i64, y: i64| {
                [(-16, 0), (0, -16), (16, 0), (0, 16)]
                    .map(|(u, v)| {
                        IntPoint::<I>::new(
                            I::try_from(sign * (limit - 32 - x - u)).ok().unwrap(),
                            I::try_from(-sign * (limit - 32 - y - v)).ok().unwrap(),
                        )
                    })
                    .to_vec()
            };
            // Overlapping x extents form one component. Offset the second
            // diamond to put the true crossings on half-grid coordinates.
            let mut a = Vec::new();
            let mut b = Vec::new();
            for i in 0..512 {
                let x = i * 8;
                let y = (i % 16) * 64;
                a.push(diamond(x, y));
                b.push(diamond(x + 3, y + 4));
            }
            for op in [Intersect, Union, Difference, Xor] {
                let run = |solver| {
                    Overlay::<I>::from_subj_and_clip_custom(&a, &b, Default::default(), solver)
                        .overlay(op, NonZero)
                };
                let expected = run(Solver::LIST);
                let got = run(Solver::FRAG);
                assert!(!expected.is_empty());
                assert_eq!(got.len(), expected.len());
                for (shape, want) in got.iter().zip(expected) {
                    assert_eq!(*shape, want);
                }
            }
        }
    }
    check::<i16>(1 << 14);
    check::<i32>(1 << 30);
    check::<i64>(1 << 62);
}

#[test]
fn grouped_holes_keep_their_owner_in_both_engines() {
    use i_overlay::core::{integer::OverlayInt, solver::Solver};
    use i_overlay::float::overlay::FloatOverlay;
    let mut outer = Vec::new();
    let mut inner = Vec::new();
    for col in 0..40 {
        for row in 0..if col % 2 == 0 { 128 } else { 1 } {
            let x = (col * 32) as f64;
            let y = (row * 32) as f64;
            outer.push(rect(x, y, x + 20., y + 20.));
            inner.push(rect(x + 2., y + 3., x + 13., y + 17.));
        }
    }
    fn check<I: OverlayInt>(outer: &[Ring], inner: &[Ring]) {
        for solver in [Solver::FRAG, Solver::AUTO] {
            let mut op = FloatOverlay::<[f64; 2], I>::from_subj_and_clip_custom(
                &outer,
                &inner,
                Default::default(),
                solver,
            );
            let shapes = op.overlay(Difference, NonZero);
            assert_eq!(shapes.len(), outer.len());
            let mut seen = vec![false; outer.len()];
            for shape in shapes {
                assert_eq!(shape.len(), 2);
                let x = shape[0].iter().map(|p| p[0]).fold(f64::INFINITY, f64::min);
                let y = shape[0].iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
                let col = (x / 32.) as usize;
                let index = col / 2 * 129 + col % 2 * 128 + (y / 32.) as usize;
                assert!(!seen[index]);
                seen[index] = true;
                for (ring, want) in shape.iter().zip([&outer[index], &inner[index]]) {
                    assert_eq!(ring.len(), 4);
                    assert!(want.iter().all(|p| ring.contains(p)));
                }
            }
        }
    }
    check::<i32>(&outer, &inner);
    check::<i64>(&outer, &inner);
}

#[test]
fn mixed_rounded_groups_match_list() {
    use i_overlay::core::solver::Solver;
    use i_overlay::float::overlay::FloatOverlay;
    let mut a = Vec::new();
    let mut b = Vec::new();
    for col in 0..32 {
        for row in 0..if col % 2 == 0 { 96 } else { 2 } {
            let x = (col * 64) as f64;
            let y = (row * 64) as f64;
            let shift = ((col * 31 + row * 13) % 9) as f64;
            a.push(vec![[x, y], [x + 47., y + shift], [x + 3., y + 49.]]);
            b.push(vec![[x, y + 32.], [x + 35., y], [x + 33., y + 50. - shift]]);
        }
    }
    for rule in [Union, Intersect, Difference, Xor] {
        for fill in [EvenOdd, NonZero] {
            let solve = |solver| {
                FloatOverlay::<[f64; 2], i32>::from_subj_and_clip_custom(&a, &b, Default::default(), solver)
                    .overlay(rule, fill)
            };
            let expected = solve(Solver::LIST);
            for solver in [Solver::FRAG, Solver::AUTO] {
                let actual = solve(solver);
                assert_eq!(actual.len(), expected.len());
                for (i, (s, t)) in actual.iter().zip(&expected).enumerate() {
                    assert_eq!(s, t, "shape {i}, {rule:?}, {fill:?}");
                }
            }
        }
    }
}

fn rect(x: f64, y: f64, r: f64, t: f64) -> Ring {
    vec![[x, y], [r, y], [r, t], [x, t]]
}

fn area(shapes: &[Vec<Ring>]) -> f64 {
    shapes
        .iter()
        .map(|s| {
            s.iter()
                .map(|r| {
                    assert!(r.len() >= 3);
                    r.iter()
                        .zip(r.iter().cycle().skip(1))
                        .map(|(a, b)| a[0] * b[1] - a[1] * b[0])
                        .sum::<f64>()
                        / 2.
                })
                .sum::<f64>()
                .abs()
        })
        .sum()
}

#[test]
fn rectangle_sweep() {
    let a = rect(0., 0., 8., 6.);
    for x in -12..=12 {
        for y in -12..=12 {
            let b = rect(x as f64, y as f64, (x + 5) as f64, (y + 4) as f64);
            let common = ((8.min(x + 5) - 0.max(x)).max(0) * (6.min(y + 4) - 0.max(y)).max(0)) as f64;
            for (op, want) in [
                (Intersect, common),
                (Union, 68. - common),
                (Difference, 48. - common),
                (Xor, 68. - 2. * common),
            ] {
                for fill in [NonZero, EvenOdd] {
                    for result in [a.overlay(&b, op, fill), a.overlay_as::<i64>(&b, op, fill)] {
                        assert_eq!(area(&result), want, "{x} {y} {op:?} {fill:?}");
                    }
                }
            }
        }
    }
}

#[test]
fn nested_winding() {
    let outer = rect(0., 0., 10., 10.);
    for reverse in [false, true] {
        let mut inner = rect(2., 2., 8., 8.);
        if reverse {
            inner.reverse();
        }
        let a = vec![outer.clone(), inner];
        for (fill, want) in [
            (EvenOdd, 64.),
            (NonZero, if reverse { 64. } else { 100. }),
            (Positive, if reverse { 64. } else { 100. }),
            (Negative, 0.),
        ] {
            for s in [
                a.overlay(&outer, Subject, fill),
                a.overlay_as::<i64>(&outer, Subject, fill),
            ] {
                assert_eq!(area(&s), want, "{reverse} {fill:?}");
                assert_eq!(s.len(), usize::from(want > 0.));
                if want > 0. {
                    assert_eq!(s[0].len(), if want == 64. { 2 } else { 1 });
                }
            }
        }
    }
}

#[test]
fn nearly_parallel_edges() {
    // Two thin triangles intersect at (w/2, 1) above a shared base.
    for w in [16., 1024., 65536., 1048576.] {
        let a = vec![[0., 0.], [w, 0.], [w, 2.]];
        let b = vec![[0., 0.], [w, 0.], [0., 2.]];
        for s in [
            a.overlay(&b, Intersect, NonZero),
            a.overlay_as::<i64>(&b, Intersect, NonZero),
        ] {
            assert_eq!(area(&s), w / 2.);
            assert!(s[0][0].contains(&[w / 2., 1.]));
        }
    }
}

#[test]
fn gap_resolution() {
    let a = rect(0., 0., 10., 1.);
    for gap in [0.001, 0.01] {
        for w in [1000., 100000., 1e6, 1e7, 1e8] {
            let b = rect(10. + gap, 0., w, 1.);
            let n = a.overlay(&b, Union, NonZero).len();
            let wide = a.overlay_as::<i64>(&b, Union, NonZero).len();
            let grid =
                i_overlay::i_float::adapter::FloatPointAdapter::<[f64; 2], i32>::with_iter_conservative(
                    a.iter().chain(b.iter()),
                );
            let merged = grid.float_to_int(&a[1]) == grid.float_to_int(&b[0]);
            println!(
                "gap={gap} span={w} step={} merged={merged} i32={n} i64={wide} expected=2",
                grid.inv_scale()
            );
            assert_eq!(n, if merged { 1 } else { 2 });
            assert_eq!(wide, 2);
            if w <= 1e6 || (w == 1e7 && gap == 0.01) {
                assert_eq!(n, 2, "gap={gap} span={w}");
            }
        }
    }
}

#[test]
#[ignore = "Known i32 resolution limit at large spans. Run explicitly to check for a fix."]
fn large_span_i32_preserves_gaps() {
    let a = rect(0., 0., 10., 1.);
    let mut failures = Vec::new();
    for (gap, w) in [(0.001, 1e7), (0.001, 1e8), (0.01, 1e8)] {
        let b = rect(10. + gap, 0., w, 1.);
        let count = a.overlay(&b, Union, NonZero).len();
        if count != 2 {
            failures.push((gap, w, count));
        }
    }
    assert!(failures.is_empty(), "(gap, span, count) = {failures:?}");
}
