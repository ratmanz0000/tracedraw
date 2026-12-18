mod grid;
mod tree;
use arrayvec::ArrayVec;
use grid::{Adaptive, Grid, Hybrid};
use kurbo::{CubicBez, ParamCurveExtrema, Rect};
use std::{hint::black_box, time::Instant};
use tree::Tree;

fn hit(b: Rect, q: Rect) -> bool {
    (b.x0 <= q.x1) & (b.x1 >= q.x0) & (b.y0 <= q.y1) & (b.y1 >= q.y0)
}
enum Index {
    Fixed(Grid),
    Adaptive(Adaptive),
    Hybrid(Hybrid),
    Fine(Hybrid<true>),
    Auto(Hybrid<true, true>),
    Local(grid::Local),
    Fast(grid::Local<true>),
    Wide(grid::Local<true, true>),
    Packed(Tree),
}
impl Index {
    fn new(kind: &str, b: &[Rect], w: usize) -> Self {
        match kind {
            "Grid" => {
                let mut g = Grid::new(w, 8, 0., 0.);
                for (i, &r) in b.iter().enumerate() {
                    g.insert(i as u32, r)
                }
                Self::Fixed(g)
            }
            "Adaptive" => {
                let mut g = Adaptive::new(w);
                for (i, &r) in b.iter().enumerate() {
                    g.insert(i as u32, r, b)
                }
                Self::Adaptive(g)
            }
            "Hybrid" => {
                let mut g = Hybrid::new(w);
                for (i, &r) in b.iter().enumerate() {
                    g.insert(i as u32, r, b)
                }
                Self::Hybrid(g)
            }
            "Fine" => Self::Fine(Hybrid::build(w, b)),
            "Auto" => Self::Auto(Hybrid::build(w, b)),
            "Local" => Self::Local(grid::Local::build(w, b)),
            "Fast" => Self::Fast(grid::Local::build(w, b)),
            "Wide" => Self::Wide(grid::Local::build(w, b)),
            "BVH" => Self::Packed(Tree::build_tree(b, true)),
            _ => Self::Packed(Tree::build(b)),
        }
    }
    fn query(&self, q: Rect, b: &[Rect], out: &mut Vec<u32>) {
        out.clear();
        match self {
            Self::Fixed(g) => g.find(q, b, out),
            Self::Fine(g) => g.find(q, b, out),
            Self::Auto(g) => g.find(q, b, out),
            Self::Local(g) => g.find(q, b, out),
            Self::Fast(g) => g.find(q, b, out),
            Self::Wide(g) => g.find(q, b, out),
            Self::Hybrid(g) => g.find(q, b, out),
            Self::Adaptive(g) => g.find(q, b, out),
            Self::Packed(t) => t.find(0, q, b, out),
        }
        out.sort_unstable();
        out.dedup()
    }
    fn edit(&mut self, i: usize, r: Rect, b: &mut [Rect]) {
        let old = std::mem::replace(&mut b[i], r);
        let id = i as u32;
        match self {
            Self::Fixed(g) => {
                g.remove(id, old);
                g.insert(id, r)
            }
            Self::Adaptive(g) => {
                g.remove(id, old);
                g.insert(id, r, b)
            }
            Self::Fine(g) => {
                g.remove(id, old);
                g.insert(id, r, b)
            }
            Self::Hybrid(g) => {
                g.remove(id, old);
                g.insert(id, r, b)
            }
            Self::Packed(t) => t.update(i, b),
            Self::Auto(g) => g.replace(id, old, r, b),
            Self::Local(g) => g.replace(id, old, r, b),
            Self::Fast(g) => g.replace(id, old, r, b),
            Self::Wide(g) => g.replace(id, old, r, b),
        }
    }
    fn references(&self, n: usize) -> usize {
        match self {
            Self::Fixed(g) => g.references(),
            Self::Adaptive(g) => g.references(),
            Self::Fine(g) => g.references(),
            Self::Auto(g) => g.references(),
            Self::Local(g) => g.references(),
            Self::Fast(g) => g.references(),
            Self::Wide(g) => g.references(),
            Self::Hybrid(g) => g.references(),
            Self::Packed(_) => n,
        }
    }
    fn bytes(&self) -> usize {
        match self {
            Self::Fixed(g) => g.bytes(),
            Self::Adaptive(g) => g.bytes(),
            Self::Fine(g) => g.bytes(),
            Self::Auto(g) => g.bytes(),
            Self::Local(g) => g.bytes(),
            Self::Fast(g) => g.bytes(),
            Self::Wide(g) => g.bytes(),
            Self::Hybrid(g) => g.bytes(),
            Self::Packed(t) => t.bytes(),
        }
    }
    fn layout(&self) -> [usize; 4] {
        match self {
            Self::Fine(g) => g.layout(),
            Self::Hybrid(g) => g.layout(),
            Self::Auto(g) => g.layout(),
            Self::Local(g) => g.layout(),
            Self::Fast(g) => g.layout(),
            Self::Wide(g) => g.layout(),
            _ => [0; 4],
        }
    }
}
struct Random(u64);
impl Random {
    fn next(&mut self) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        (self.0 >> 32) as usize
    }
    fn unit(&mut self) -> f64 {
        self.next() as f64 / 4294967296.
    }
    fn point(&mut self, w: usize, dense: bool) -> (f64, f64) {
        let mut axis = || {
            if dense {
                (self.next() % (w / 64) * 64) as f64 + 28. + 8. * self.unit()
            } else {
                self.unit() * w as f64
            }
        };
        (axis(), axis())
    }
}
// Curves are generated once. Timing starts with identical exact bounds.
fn scene(n: usize, w: usize, dense: bool) -> Vec<Rect> {
    generate(n, w, dense, false)
}
fn generate(n: usize, w: usize, dense: bool, mixed: bool) -> Vec<Rect> {
    let mut rng = Random(1597);
    (0..n)
        .map(|i| {
            let special = i % 10 == 0;
            let (x, y) = rng.point(w, dense && !special);
            let (dx, dy) = if mixed {
                // Three spatially distinct populations with a uniform background.
                match (x as usize / 64 + y as usize / 64) % 3 {
                    0 => (0.5, 0.25),
                    1 => (1.5, 0.75),
                    _ => (3., 2.),
                }
            } else if !dense && special {
                if i % 20 == 0 { (64., 8.) } else { (8., 64.) }
            } else {
                (0.5, 0.25)
            };
            CubicBez::new(
                (x - dx, y - dy),
                (x - dx * 0.5, y + dy),
                (x + dx * 0.5, y - dy),
                (x + dx, y + dy),
            )
            .bounding_box()
        })
        .collect()
}
fn queries(w: usize, dense: bool) -> Vec<Rect> {
    let mut rng = Random(73);
    (0..64)
        .map(|_| {
            let (x, y) = rng.point(w, dense);
            Rect::new(x - 2., y - 2., x + 2., y + 2.)
        })
        .collect()
}
fn verify(index: &Index, b: &[Rect], qs: &[Rect]) {
    let mut out = Vec::new();
    for &q in qs {
        index.query(q, b, &mut out);
        let scan = b
            .iter()
            .enumerate()
            .filter(|(_, r)| hit(**r, q))
            .map(|(i, _)| i as u32);
        assert!(
            out.iter().copied().eq(scan),
            "index disagrees with linear scan"
        );
    }
}
fn stats(mut values: Vec<f64>) -> (f64, f64) {
    values.sort_by(f64::total_cmp);
    (values[values.len() / 2], values[values.len() * 95 / 100])
}
fn search(idx: &Index, b: &[Rect], qs: &[Rect]) -> (f64, f64, usize) {
    let mut out = Vec::new();
    let mut samples = Vec::new();
    let mut total = 0;
    for pass in 0..4 {
        for &q in qs {
            let start = Instant::now();
            idx.query(black_box(q), b, &mut out);
            black_box(&out);
            let elapsed = start.elapsed().as_secs_f64() * 1e6;
            if pass > 0 {
                samples.push(elapsed);
                total += out.len()
            }
        }
    }
    let hits = total / samples.len();
    let (med, p95) = stats(samples);
    (med, p95, hits)
}
fn movement(rng: &mut Random, b: &[Rect], w: usize) -> (usize, Rect) {
    let i = rng.next() % b.len();
    let r = b[i];
    let wrap = |z: f64, d: f64| (z + d).rem_euclid(w as f64) - z;
    let dx = wrap(r.center().x, 128. * rng.unit() - 64.);
    let dy = wrap(r.center().y, 128. * rng.unit() - 64.);
    (i, Rect::new(r.x0 + dx, r.y0 + dy, r.x1 + dx, r.y1 + dy))
}
fn run(n: usize, w: usize, dense: bool, kind: &str) {
    measure(n, w, dense, kind, false)
}
fn measure(n: usize, w: usize, dense: bool, kind: &str, mixed: bool) {
    let mut b = if mixed {
        generate(n, w, true, true)
    } else {
        scene(n, w, dense)
    };
    let qs = queries(w, dense);
    let start = Instant::now();
    let mut idx = Index::new(kind, &b, w);
    let build = start.elapsed().as_secs_f64() * 1000.;
    let mib = |i: &Index| i.bytes() as f64 / 1048576.;
    let mem = mib(&idx);
    let refs = idx.references(n);
    let [one, two, four, _] = idx.layout();
    let check = [qs[0], qs[31], Rect::new(32., 32., 32., 32.)];
    verify(&idx, &b, &check);
    let small: Vec<_> = qs.iter().map(|q| q.inset(-1.75)).collect();
    verify(&idx, &b, &small[..2]);
    let (small_before, _, small_hits) = search(&idx, &b, &small);
    let (before, p95, hits) = search(&idx, &b, &qs);
    let mut rng = Random(701);
    let mut times = Vec::with_capacity(1000);
    let mut moves = ArrayVec::<_, 64>::new();
    for step in 0..1000 {
        moves.clear();
        while !moves.is_full() {
            moves.push(movement(&mut rng, &b, w))
        }
        let start = Instant::now();
        for &(i, r) in &moves {
            idx.edit(i, r, &mut b)
        }
        times.push(start.elapsed().as_secs_f64() * 1e6);
        if step == 499 {
            verify(&idx, &b, &check)
        }
    }
    let (after, end95, final_hits) = search(&idx, &b, &qs);
    verify(&idx, &b, &check);
    verify(&idx, &b, &small[..2]);
    let (small_after, _, small_end_hits) = search(&idx, &b, &small);
    let (edit, edit95) = stats(times);
    let scenario = if mixed {
        "mixed"
    } else if dense {
        "dense"
    } else {
        "crossing"
    };
    let [one_end, two_end, four_end, resizes] = idx.layout();
    println!(
        "{n},{scenario},{kind},{build:.3},{before:.3},{p95:.3},{hits},{edit:.3},{edit95:.3},{after:.3},{end95:.3},{final_hits},{mem:.3},{:.3},{small_before:.3},{small_hits},{small_after:.3},{small_end_hits},{refs},{},{one},{two},{four},{one_end},{two_end},{four_end},{resizes}",
        mib(&idx),
        idx.references(n)
    );
}
fn main() {
    println!(
        "curves,scene,index,build_ms,query_us,query_p95_us,hits,edit64_us,edit64_p95_us,after_us,after_p95_us,after_hits,index_MiB,after_MiB,small_us,small_hits,small_after_us,small_after_hits,references,after_references,step1,step2,step4,end1,end2,end4,resizes"
    );
    if std::env::args().any(|arg| arg == "--wide") {
        let mut order = ["Grid", "Local", "Fast", "Wide"];
        match std::env::args().nth(1).as_deref() {
            Some("second") => order.rotate_left(1),
            Some("third") => order.rotate_left(2),
            Some("fourth") => order.rotate_left(3),
            _ => {}
        }
        let short = std::env::args().any(|arg| arg == "--short");
        for (n, w) in [(100_000, 320), (1_000_000, 1024), (5_000_000, 2240)] {
            for (dense, mixed) in [(true, false), (false, false), (true, true)] {
                if dense == short {
                    for kind in order {
                        measure(n, w, dense, kind, mixed);
                    }
                }
            }
        }
        return;
    }
    if std::env::args().any(|arg| arg == "--fast") {
        let mut order = ["Grid", "Local", "Fast"];
        match std::env::args().nth(1).as_deref() {
            Some("second") => order.rotate_left(1),
            Some("third") => order.rotate_left(2),
            _ => {}
        }
        if std::env::args().any(|arg| arg == "--reverse") {
            order.reverse();
        }
        for (n, w) in [(100_000, 320), (1_000_000, 1024), (5_000_000, 2240)] {
            for (dense, mixed) in [(true, false), (false, false), (true, true)] {
                for kind in order {
                    measure(n, w, dense, kind, mixed);
                }
            }
        }
        return;
    }
    if std::env::args().any(|arg| arg == "--local") {
        let mut order = [
            "Grid", "Adaptive", "Hybrid", "Fine", "Auto", "Local", "Fast", "Wide", "RTree", "BVH",
        ];
        match std::env::args().nth(1).as_deref() {
            Some("second") => order.reverse(),
            Some("third") => order.rotate_left(3),
            _ => {}
        }
        for (n, w) in [(100_000, 320), (1_000_000, 1024), (5_000_000, 2240)] {
            for (dense, mixed) in [(true, false), (false, false), (true, true)] {
                for kind in order {
                    if std::env::args().nth(3).is_none_or(|filter| filter == kind) {
                        measure(n, w, dense, kind, mixed)
                    }
                }
            }
        }
        return;
    }
    if std::env::args().any(|arg| arg == "--auto") {
        let mut order = ["Hybrid", "Fine", "Auto"];
        match std::env::args().nth(1).as_deref() {
            Some("second") => order.rotate_left(1),
            Some("third") => order.rotate_left(2),
            _ => {}
        }
        if std::env::args().any(|arg| arg == "--reverse") {
            order.reverse()
        }
        for (n, w) in [(100_000, 320), (1_000_000, 1024), (5_000_000, 2240)] {
            for (dense, mixed) in [(true, false), (false, false), (true, true)] {
                for kind in order {
                    measure(n, w, dense, kind, mixed)
                }
            }
        }
        return;
    }
    let mut order = ["Grid", "Adaptive", "Hybrid", "Fine", "RTree"];
    match std::env::args().nth(1).as_deref() {
        Some("second") => order.rotate_left(1),
        Some("third") => order.rotate_left(2),
        Some("fourth") => order.rotate_left(3),
        Some("fifth") => order.rotate_left(4),
        _ => {}
    }
    for (n, w) in [(100_000, 320), (1_000_000, 1024), (5_000_000, 2240)] {
        for dense in [true, false] {
            for kind in order {
                run(n, w, dense, kind)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_windows_after_moves() {
        for dense in [true, false] {
            for kind in [
                "Grid", "Adaptive", "Hybrid", "Fine", "Auto", "Local", "Fast", "Wide", "RTree",
                "BVH",
            ] {
                let mut bounds = scene(4099, 64, dense);
                let mut idx = Index::new(kind, &bounds, 64);
                let mut qs = queries(64, dense);
                qs.extend(queries(64, dense).into_iter().map(|r| r.inset(-1.75)));
                qs.extend([
                    Rect::new(-200., -200., 200., 200.),
                    Rect::new(8., 8., 8., 8.),
                    Rect::new(-90., -90., -70., -70.),
                ]);
                let mut rng = Random(701);
                for _ in 0..4 {
                    verify(&idx, &bounds, &qs);
                    for _ in 0..1000 {
                        let (i, r) = movement(&mut rng, &bounds, 64);
                        idx.edit(i, r, &mut bounds);
                    }
                }
                verify(&idx, &bounds, &qs);
            }
        }
    }

    #[test]
    fn crossing_thresholds_and_edges() {
        let r = Rect::new(0., 0., 8., 8.);
        let mut b = vec![r; 300];
        for kind in [
            "Adaptive", "Hybrid", "Fine", "Auto", "Local", "Fast", "Wide",
        ] {
            let mut idx = Index::new(kind, &b, 64);
            let probes = [
                Rect::new(8., 8., 8., 8.),
                Rect::new(0., 0., 0., 0.),
                Rect::new(7., 6., 7., 6.),
                Rect::new(33., 32., 33., 32.),
                Rect::new(-1., -1., -1., -1.),
                Rect::new(65., 65., 66., 66.),
            ];
            for rect in [
                Rect::new(-2., -2., 66., 66.),
                Rect::new(31., 31., 33., 33.),
                r,
            ] {
                verify(&idx, &b, &probes);
                for i in 0..b.len() {
                    idx.edit(i, rect, &mut b);
                    if i % 17 == 0 {
                        verify(&idx, &b, &probes);
                    }
                }
            }
            verify(&idx, &b, &probes);
        }
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;

    #[test]
    fn bulk_and_incremental_membership_match() {
        let mut b = scene(4099, 64, true);
        b.extend(scene(2221, 64, false));
        b.extend([Rect::new(0., 0., 32., 32.), Rect::new(-1., -1., 3., 3.)]);
        let bulk = Index::new("Fine", &b, 64);
        let mut streamed = Hybrid::<true>::new(64);
        for (i, &r) in b.iter().enumerate() {
            streamed.insert(i as u32, r, &b);
        }
        let incremental = Index::Fine(streamed);
        assert_eq!(bulk.references(b.len()), incremental.references(b.len()));
        for dense in [true, false] {
            let qs = queries(64, dense);
            verify(&bulk, &b, &qs);
            verify(&incremental, &b, &qs);
        }
    }

    #[test]
    fn quantized_edges_and_coarse_moves_match_scan() {
        let mut b = Vec::new();
        let mut probes = Vec::new();
        for i in -8..=40 {
            let v = f64::from(i) * 2.0;
            for x in [v.next_down(), v, v.next_up(), v + 0.125, v + 0.25] {
                b.push(Rect::new(x - 12., x, x, x + 64.));
                b.push(Rect::new(x, x - 4., x + 96., x));
                b.push(Rect::new(x, x, x + 8., x + 1.));
                probes.push(Rect::new(x, x, x, x));
                probes.push(Rect::new(x - 1., x, x, x + 0.25));
            }
        }
        probes.extend(queries(64, false));
        for kind in ["Fast", "Wide"] {
            let mut bounds = b.clone();
            let mut idx = Index::new(kind, &bounds, 64);
            verify(&idx, &bounds, &probes);
            for next in [
                Rect::new(1., 1., 1.5, 1.5),
                Rect::new(1., 1., 9., 9.),
                Rect::new(-10., -2., 70., 80.),
            ] {
                for i in 0..bounds.len() {
                    idx.edit(i, next, &mut bounds);
                    if i % 257 == 0 {
                        verify(&idx, &bounds, &probes);
                    }
                }
                verify(&idx, &bounds, &probes);
                let rebuilt = Index::new(kind, &bounds, 64);
                assert_eq!(
                    idx.references(bounds.len()),
                    rebuilt.references(bounds.len())
                );
            }
        }
    }

    #[test]
    fn local_switches_between_flat_and_nested_without_duplicates() {
        let wide = Rect::new(1., 1., 9., 9.);
        let short = Rect::new(1., 1., 1.5, 1.5);
        let mut b = vec![wide; 700];
        let mut idx = Index::new("Local", &b, 64);
        let probes = [
            wide,
            short,
            Rect::new(9., 9., 9., 9.),
            Rect::new(9_f64.next_up(), 9., 10., 10.),
        ];
        assert_eq!(idx.layout(), [0; 4]);
        for (r, layout) in [(short, [1, 0, 0]), (wide, [0, 0, 0]), (short, [1, 0, 0])] {
            for i in 0..b.len() {
                let before = idx.layout();
                idx.edit(i, r, &mut b);
                if idx.layout() != before {
                    verify(&idx, &b, &probes);
                }
            }
            assert_eq!(idx.layout()[..3], layout);
            assert_eq!(idx.references(b.len()), b.len());
            verify(&idx, &b, &probes);
        }
        let outside = Rect::new(70., 70., 78., 78.);
        for (i, r) in [
            outside,
            Rect::new(-9., -9., -1., -1.),
            Rect::new(0., 0., 8_f64.next_up(), 1.),
        ]
        .into_iter()
        .enumerate()
        {
            idx.edit(i, r, &mut b);
            verify(&idx, &b, &[r, Rect::new(r.x1, r.y1, r.x1, r.y1)]);
        }
    }

    #[test]
    fn auto_mixed_windows_match_scan_during_moves() {
        for kind in ["Auto", "Local", "Fast", "Wide"] {
            let mut b = generate(12000, 128, true, true);
            let mut idx = Index::new(kind, &b, 128);
            let mut rng = Random(701);
            let mut probes = queries(128, true);
            probes.extend(queries(128, false).into_iter().map(|q| q.inset(-1.75)));
            verify(&idx, &b, &probes);
            for _ in 0..4 {
                for _ in 0..3000 {
                    let (i, r) = movement(&mut rng, &b, 128);
                    idx.edit(i, r, &mut b);
                }
                verify(&idx, &b, &probes);
            }
        }
    }

    #[test]
    fn auto_rebalances_after_changes_in_size_and_density() {
        let short = Rect::new(1., 1., 2., 1.5);
        let mut b = vec![short; 700];
        let mut idx = Index::new("Auto", &b, 64);
        let probes = [
            short,
            Rect::new(7., 7., 7., 7.),
            Rect::new(32., 32., 33., 33.),
        ];
        assert_eq!(idx.layout(), [1, 0, 0, 0]);
        for (count, next, expected) in [
            (700, Rect::new(1., 1., 7., 7.), [0, 0, 1]),
            (700, short, [1, 0, 0]),
            (330, probes[2], [0, 2, 0]),
            (330, short, [1, 0, 0]),
        ] {
            for i in 0..count {
                let before = idx.layout();
                idx.edit(i, next, &mut b);
                if before != idx.layout() {
                    verify(&idx, &b, &probes);
                }
            }
            verify(&idx, &b, &probes);
            assert_eq!(idx.layout()[..3], expected);
        }
        assert_eq!(idx.references(b.len()), b.len());
    }

    #[test]
    fn one_reference_per_short_curve_even_on_boundaries() {
        for kind in ["Hybrid", "Fine", "Auto", "Local", "Fast", "Wide"] {
            let mut b = vec![Rect::new(7.75, 7.5, 9.75, 9.5); 400];
            let mut idx = Index::new(kind, &b, 64);
            let probes = [
                Rect::new(7.75, 7.5, 7.75, 7.5),
                Rect::new(9.75, 9.5, 9.75, 9.5),
                Rect::new(9.75_f64.next_up(), 9.5, 10., 10.),
                Rect::new(8., 8., 8., 8.),
                Rect::new(64., 64., 66., 66.),
                Rect::new(-1., -1., 0., 0.),
            ];
            assert_eq!(idx.references(b.len()), b.len());
            verify(&idx, &b, &probes);
            for i in 0..b.len() {
                let x = if i % 2 == 0 { -1. } else { 64. };
                idx.edit(i, Rect::new(x, x, x + 1., x + 1.), &mut b);
                assert_eq!(idx.references(b.len()), b.len());
                if i % 25 == 0 {
                    verify(&idx, &b, &probes);
                }
            }
            verify(&idx, &b, &probes);
        }
    }

    #[test]
    fn mixed_membership_survives_merging_and_resplitting() {
        for kind in ["Hybrid", "Fine", "Auto", "Local", "Fast", "Wide"] {
            let mut b = vec![Rect::new(1., 1., 7., 7.); 260];
            let mut idx = Index::new(kind, &b, 64);
            let windows: Vec<_> = (0..=16)
                .map(|i| {
                    let t = f64::from(i) * 0.5;
                    Rect::new(t, t, t, t)
                })
                .collect();
            for next in [
                Rect::new(0., 0., 2., 2.),
                Rect::new(-50., 0., 50., 2.),
                Rect::new(1., 1., 7., 7.),
            ] {
                for i in 0..200 {
                    idx.edit(i, next, &mut b);
                    if i % 21 == 0 {
                        verify(&idx, &b, &windows);
                    }
                }
                verify(&idx, &b, &windows);
            }
        }
    }
}
