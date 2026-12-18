#[allow(dead_code)]
mod stress {
    include!("../src/main.rs");
    use kurbo::CubicBatch;

    fn sample(batch: &CubicBatch, qs: &[Rect]) -> (f64, f64, usize) {
        let mut out = Vec::new();
        let mut times = Vec::new();
        let mut hits = 0;
        for pass in 0..4 {
            for &q in qs {
                let start = Instant::now();
                out.clear();
                out.extend(batch.visible_indices(black_box(q)).map(|i| i as u32));
                black_box(&out);
                let us = start.elapsed().as_secs_f64() * 1e6;
                if pass > 0 {
                    times.push(us);
                    hits += out.len();
                }
            }
        }
        let mean = hits / times.len();
        let (med, p95) = stats(times);
        (med, p95, mean)
    }

    pub fn compare() {
        println!(
            "curves,scene,index,build_with_bounds_ms,query_us,query_p95_us,hits,small_us,small_p95_us,small_hits"
        );
        for (n, w) in [(100_000, 320), (1_000_000, 1024), (5_000_000, 2240)] {
            for (scene, dense, mixed) in [
                ("dense", true, false),
                ("crossing", false, false),
                ("mixed", true, true),
            ] {
                let b = generate(n, w, dense, mixed);
                let curves: Vec<_> = b
                    .iter()
                    .map(|r| {
                        let dx = r.width() * 0.25;
                        CubicBez::new(
                            (r.x0, r.y0),
                            (r.x0 + dx, r.y1),
                            (r.x1 - dx, r.y0),
                            (r.x1, r.y1),
                        )
                    })
                    .collect();
                drop(b);
                let start = Instant::now();
                let Some(batch) = CubicBatch::new(&curves) else {
                    eprintln!("Invalid generated geometry");
                    return;
                };
                let build = start.elapsed().as_secs_f64() * 1000.;
                drop(curves);
                let qs = queries(w, dense);
                let small: Vec<_> = qs.iter().map(|q| q.inset(-1.75)).collect();
                for &q in [qs[0], qs[31], small[0], small[1]].iter() {
                    assert!(
                        batch.visible_indices(q).eq(batch
                            .bounds()
                            .iter()
                            .enumerate()
                            .filter(|(_, r)| hit(**r, q))
                            .map(|(i, _)| i))
                    );
                }
                let (s, sp, sh) = sample(&batch, &small);
                let (m, p, h) = sample(&batch, &qs);
                println!("{n},{scene},CubicBatch,{build:.3},{m:.3},{p:.3},{h},{s:.3},{sp:.3},{sh}");
            }
        }
    }
}
fn main() {
    stress::compare();
}
