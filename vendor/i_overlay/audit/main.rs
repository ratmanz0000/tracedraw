#[allow(dead_code)]
mod geom {
    pub mod line_range {
        include!("../src/geom/line_range.rs");
    }
    pub mod x_segment {
        include!("../src/geom/x_segment.rs");
    }
}
mod fixtures;
mod polygons;
#[cfg(not(test))]
mod segments;
struct Rng(u64);
impl Rng {
    fn next(&mut self, m: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % m
    }
}
use i_overlay::{
    core::{fill_rule::FillRule::*, integer::OverlayInt, overlay_rule::OverlayRule::*, solver::Solver},
    float::overlay::FloatOverlay,
};
use std::time::Instant;
type Ring = Vec<[f64; 2]>;
type Shapes = Vec<Vec<Ring>>;
const MODES: [(&str, Solver); 4] = [
    ("List", Solver::LIST),
    ("Tree", Solver::TREE),
    ("Frag", Solver::FRAG),
    ("Auto", Solver::AUTO),
];
fn rect(x: f64, y: f64, w: f64, h: f64) -> Ring {
    vec![[x, y], [x + w, y], [x + w, y + h], [x, y + h]]
}
fn solve<I: OverlayInt>(a: &[Ring], b: &[Ring], s: Solver) -> Shapes {
    FloatOverlay::<[f64; 2], I>::from_subj_and_clip_custom(&a, &b, Default::default(), s)
        .overlay(Intersect, NonZero)
}
fn run(a: &[Ring], b: &[Ring], mode: usize) -> Shapes {
    let s = MODES[mode % 4].1;
    if mode < 4 {
        solve::<i32>(a, b, s)
    } else {
        solve::<i64>(a, b, s)
    }
}
fn bench(kind: &str, n: usize) {
    let quick = std::env::args().nth(1).as_deref() == Some("short");
    let local = std::env::args().nth(1).as_deref() == Some("local");
    let compare = std::env::args().nth(1).as_deref() == Some("tree-frag");
    let mut a = Vec::new();
    let mut b = Vec::new();
    let rows = match kind {
        "line" | "mixed" => 1,
        "dense" | "angled" | "reverse" | "shallow" | "steep" | "oblique" => 128,
        "medium" => 16,
        "long" => n,
        _ => unreachable!(),
    };
    let w = if kind == "long" { 16384. } else { 8. };
    for i in 0..n {
        let (col, row) = if kind == "mixed" {
            let k = i % 256;
            (i / 256 * 129 + k.min(128), k.saturating_sub(128))
        } else {
            (i / rows, i % rows)
        };
        let x = (col * 16) as f64;
        let y = (row * 16) as f64;
        a.push(rect(x, y, w, 8.));
        b.push(rect(x + 2., y + 2., w, 8.));
    }
    let (u, v) = match kind {
        "angled" => (1., 1.),
        "reverse" => (1., -1.),
        "shallow" => (2., 1.),
        "steep" => (1., 2.),
        "oblique" => (3., -2.),
        _ => (1., 0.),
    };
    if v != 0. {
        for p in a.iter_mut().chain(&mut b).flatten() {
            *p = [u * p[0] - v * p[1], v * p[0] + u * p[1]];
        }
    }
    let mut times = [
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ];
    let repeats = if local || compare {
        std::env::args().nth(4).unwrap().parse::<usize>().unwrap()
    } else if n <= 12500 {
        7
    } else {
        3
    };
    for rep in 0..repeats {
        for k in 0..8 {
            let m = (k + rep * 5) % 8;
            if compare && std::env::args().nth(5).is_some_and(|v| v != m.to_string()) {
                continue;
            }
            if compare && m % 4 == 0 {
                continue;
            }
            if local && (m % 4 < 2 || (n >= 125000 && m % 4 != 3)) {
                continue;
            }
            if quick && m % 4 != 3 {
                continue;
            }
            let t = Instant::now();
            let out = run(&a, &b, m);
            let ms = t.elapsed().as_secs_f64() * 1000.;
            #[cfg(feature = "audit_counts")]
            {
                let [tree, reject, cross, fragments, x, y, strip, grid, axis] =
                    i_overlay::audit_counts::take();
                eprintln!(
                    "{kind},{},{m},{tree},{reject},{cross},{fragments},{x},{y},{strip},{grid},{axis}",
                    8 * n
                );
            }
            times[m].push(ms);
            assert_eq!(out.len(), n);
            let mut seen = vec![false; n];
            for mut shape in out {
                assert_eq!(shape.len(), 1);
                if v != 0. {
                    let d = u * u + v * v;
                    for p in &mut shape[0] {
                        *p = [(u * p[0] + v * p[1]) / d, (u * p[1] - v * p[0]) / d];
                    }
                }
                let p = &shape[0];
                assert_eq!(p.len(), 4);
                let x = p.iter().map(|v| v[0]).fold(f64::INFINITY, f64::min);
                let y = p.iter().map(|v| v[1]).fold(f64::INFINITY, f64::min);
                assert_eq!((x % 16., y % 16.), (2., 2.));
                let col = ((x - 2.) / 16.) as usize;
                let row = ((y - 2.) / 16.) as usize;
                let idx = if kind == "mixed" {
                    assert!(row < 128 && (row == 0 || col % 129 == 128));
                    col / 129 * 256 + col % 129 + row
                } else {
                    assert!(row < rows);
                    col * rows + row
                };
                assert!(!seen[idx]);
                seen[idx] = true;
                for q in [[x, y], [x + w - 2., y], [x + w - 2., y + 6.], [x, y + 6.]] {
                    assert!(p.contains(&q));
                }
            }
        }
    }
    for (m, mut ts) in times.into_iter().enumerate() {
        if ts.is_empty() {
            continue;
        }
        ts.sort_by(f64::total_cmp);
        println!(
            "{kind},{},{},i{},{:.4},{:.4},{:.4}",
            8 * n,
            MODES[m % 4].0,
            if m < 4 { 32 } else { 64 },
            ts[0],
            ts[ts.len() / 2],
            ts[ts.len() - 1]
        );
    }
}
fn median(mut f: impl FnMut()) -> f64 {
    let mut t = [0.; 7];
    for v in &mut t {
        let start = Instant::now();
        f();
        *v = start.elapsed().as_secs_f64() * 1000.;
    }
    t.sort_by(f64::total_cmp);
    t[3]
}
fn main() {
    if std::env::args().nth(1).as_deref() == Some("fixtures") {
        return fixtures::audit();
    }
    if matches!(
        std::env::args().nth(1).as_deref(),
        Some("polygons" | "polygon-speed")
    ) {
        return polygons::audit();
    }
    #[cfg(not(test))]
    if matches!(
        std::env::args().nth(1).as_deref(),
        Some("segments" | "kernel-speed")
    ) {
        return segments::audit();
    }
    println!("layout,edges,requested,engine,min_ms,median_ms,max_ms");
    if matches!(std::env::args().nth(1).as_deref(), Some("local" | "tree-frag")) {
        let args = std::env::args().collect::<Vec<_>>();
        bench(&args[2], args[3].parse::<usize>().unwrap() / 8);
        return;
    }
    for kind in ["angled", "long", "medium", "line", "dense"] {
        for n in [1250, 2000, 2500, 12500, 125000, 625000] {
            if n > 12500 && std::env::args().nth(1).as_deref() == Some("short") {
                break;
            }
            if (kind == "long" && n > 2500) || (matches!(kind, "angled" | "medium") && n > 12500) {
                break;
            }
            bench(kind, n);
        }
    }
}
