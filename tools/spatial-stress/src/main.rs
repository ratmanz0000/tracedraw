mod grid;
mod tree;
use arrayvec::ArrayVec;
use grid::{Adaptive, Grid};
use kurbo::{CubicBez, ParamCurveExtrema, Rect};
use std::{hint::black_box, time::Instant};
use tree::Tree;

fn hit(b: Rect, q: Rect) -> bool {
    (b.x0 <= q.x1) & (b.x1 >= q.x0) & (b.y0 <= q.y1) & (b.y1 >= q.y0)
}
enum Index {
    Fixed(Grid),
    Adaptive(Adaptive),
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
            _ => Self::Packed(Tree::build(b)),
        }
    }
    fn query(&self, q: Rect, b: &[Rect], out: &mut Vec<u32>) {
        out.clear();
        match self {
            Self::Fixed(g) => g.find(q, b, out),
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
            Self::Packed(t) => t.update(i, b),
        }
    }
    fn bytes(&self) -> usize {
        match self {
            Self::Fixed(g) => g.bytes(),
            Self::Adaptive(g) => g.bytes(),
            Self::Packed(t) => t.bytes(),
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
    let mut rng = Random(1597);
    (0..n)
        .map(|i| {
            let special = i % 10 == 0;
            let (x, y) = rng.point(w, dense && !special);
            let (dx, dy) = if !dense && special {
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
    let mut b = scene(n, w, dense);
    let qs = queries(w, dense);
    let start = Instant::now();
    let mut idx = Index::new(kind, &b, w);
    let build = start.elapsed().as_secs_f64() * 1000.;
    let mib = |i: &Index| i.bytes() as f64 / 1048576.;
    let mem = mib(&idx);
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
    let scenario = if dense { "dense" } else { "crossing" };
    println!(
        "{n},{scenario},{kind},{build:.3},{before:.3},{p95:.3},{hits},{edit:.3},{edit95:.3},{after:.3},{end95:.3},{final_hits},{mem:.3},{:.3},{small_before:.3},{small_hits},{small_after:.3},{small_end_hits}",
        mib(&idx)
    );
}
fn main() {
    println!(
        "curves,scene,index,build_ms,query_us,query_p95_us,hits,edit64_us,edit64_p95_us,after_us,after_p95_us,after_hits,index_MiB,after_MiB,small_us,small_hits,small_after_us,small_after_hits"
    );
    let mut order = ["Grid", "Adaptive", "RTree"];
    match std::env::args().nth(1).as_deref() {
        Some("second") => order.rotate_left(1),
        Some("third") => order.rotate_left(2),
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
            for kind in ["Grid", "Adaptive", "RTree"] {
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
        let mut idx = Index::new("Adaptive", &b, 64);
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
