//! Compare independent measurements, combined batches and repeated viewport queries.
use kurbo::{CubicBatch, CubicBez, ParamCurveArclen, ParamCurveExtrema, Rect};
use std::{hint::black_box, time::Instant};
fn time<T>(mut f: impl FnMut() -> T, n: usize) -> f64 {
    let mut times = Vec::new();
    for _ in 0..n {
        let start = Instant::now();
        let out = black_box(f());
        times.push(start.elapsed().as_secs_f64() * 1000.);
        drop(out);
    }
    times.sort_by(f64::total_cmp);
    times[n / 2]
}
fn main() {
    let n = 1_000_000usize;
    let curves: Vec<_> = (0..n)
        .map(|i| {
            let x = (i % 1000) as f64;
            let y = (i / 1000) as f64;
            let h = if i % 3 == 0 { 0. } else { 0.25 };
            CubicBez::new((x, y), (x + 0.25, y + h), (x + 0.75, y - h), (x + 1., y))
        })
        .collect();
    let tol = 1e-4;
    let separate = time(
        || {
            let b: Vec<_> = curves.iter().map(ParamCurveExtrema::bounding_box).collect();
            let e: Vec<_> = curves.iter().map(ParamCurveExtrema::extrema).collect();
            let l: Vec<_> = curves.iter().map(|c| c.arclen(tol)).collect();
            (b, e, l)
        },
        5,
    );
    let full = time(|| CubicBatch::with_lengths(&curves, tol).unwrap(), 5);
    let geom = time(|| CubicBatch::new(&curves).unwrap(), 5);
    println!("{n} curves, ms: separate {separate:.3}, combined {full:.3}, geometry {geom:.3}");
    let batch = CubicBatch::with_lengths(&curves, tol).unwrap();
    for (i, c) in curves.iter().enumerate() {
        assert_eq!(batch.bounds()[i], ParamCurveExtrema::bounding_box(c));
        assert_eq!(batch.extrema()[i], c.extrema());
        assert_eq!(batch.lengths().unwrap()[i], c.arclen(tol));
    }
    println!("Ordered");
    visibility(&batch);
    drop(batch);
    let mut shuffled = curves;
    let mut seed = 7357_u64;
    for i in (1..n).rev() {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        shuffled.swap(i, (seed >> 32) as usize % (i + 1));
    }
    let shuffled_ms = time(|| CubicBatch::new(&shuffled).unwrap(), 5);
    println!("Shuffled geometry ms {shuffled_ms:.3}");
    visibility(&CubicBatch::new(&shuffled).unwrap());
}
fn visibility(batch: &CubicBatch) {
    for (name, v) in [
        ("empty", Rect::new(-10., -10., -2., -2.)),
        ("small", Rect::new(399., 399., 420., 420.)),
        ("quarter", Rect::new(250., 250., 750., 750.)),
        ("full", Rect::new(-1., -1., 1001., 1001.)),
    ] {
        let visible = |r: &Rect| (r.x1 >= v.x0) & (r.x0 <= v.x1) & (r.y1 >= v.y0) & (r.y0 <= v.y1);
        let indices = || {
            batch
                .bounds()
                .iter()
                .enumerate()
                .filter_map(|(i, r)| visible(r).then_some(i))
        };
        assert!(indices().eq(batch.visible_indices(v)));
        let count = indices().count();
        let scan = time(
            || {
                black_box(batch.bounds())
                    .iter()
                    .filter(|r| visible(r))
                    .count()
            },
            21,
        );
        let mask = time(
            || {
                batch
                    .visibility_masks(black_box(v))
                    .map(|m| m.count_ones() as usize)
                    .sum::<usize>()
            },
            21,
        );
        let direct = time(|| indices().fold(0usize, |a, i| a.wrapping_add(i)), 21);
        let indexed = time(
            || {
                batch
                    .visible_indices(black_box(v))
                    .fold(0usize, |a, i| a.wrapping_add(i))
            },
            21,
        );
        println!("{name} {count} count ms {scan:.4} {mask:.4} indices ms {direct:.4} {indexed:.4}");
    }
}
